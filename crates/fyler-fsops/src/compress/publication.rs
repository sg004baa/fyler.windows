use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    path::{Component, Path},
};

use anyhow::{Context, ensure};
use fyler_core::undo::{FileIdentity, Fingerprint};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use super::{ZipPlan, ZipProgress, source};
use crate::copy_to_new_file::{
    PublishError, TransferMilestone, create_for_publish, discard_owned, identity,
    open_approved_file, regular_fingerprint, rename_relative, require_default_stream,
    validate_publish_name,
};

/// A pinned destination directory and an optional, exclusively locked old target.
pub struct PreparedZipOutput {
    ancestors: Vec<File>,
    parent: File,
    target: OsString,
    previous: Option<File>,
}

pub fn prepare_output(
    plan: &ZipPlan,
    target: &Path,
    parent_identity: &FileIdentity,
    previous: Option<&(FileIdentity, Fingerprint)>,
) -> anyhow::Result<PreparedZipOutput> {
    super::validate_plan(plan)?;
    ensure!(target.is_absolute(), "ZIP target must be absolute");
    ensure!(
        target
            .components()
            .all(|part| !matches!(part, Component::ParentDir)),
        "ZIP target must not contain parent traversal"
    );
    let target_name = target.file_name().context("ZIP target has no filename")?;
    source::validate_component(
        target_name
            .to_str()
            .context("ZIP target name is not UTF-8")?,
    )?;
    let parent_path = target.parent().context("ZIP target has no parent")?;
    ensure!(
        parent_path.is_absolute(),
        "ZIP target parent must be absolute"
    );
    let ancestors = source::open_directory_chain_with(parent_path, true)?;
    let parent = ancestors
        .last()
        .context("Missing ZIP target parent handle")?
        .try_clone()?;
    ensure!(
        identity(&parent)? == *parent_identity,
        "ZIP target parent changed"
    );

    let selected_directories = plan.entries.iter().filter_map(|entry| {
        matches!(&entry.kind, super::InputKind::Directory).then_some(&entry.identity)
    });
    for ancestor in &ancestors {
        let id = identity(ancestor)?;
        ensure!(
            !selected_directories.clone().any(|selected| *selected == id),
            "ZIP destination is inside a selected directory"
        );
    }

    let previous = match previous {
        Some((id, fingerprint)) => {
            ensure!(
                !plan.entries.iter().any(|entry| entry.identity == *id),
                "ZIP destination aliases a selected input"
            );
            let old = open_approved_file(
                &parent,
                target_name,
                (id, fingerprint),
                true,
                FILE_SHARE_READ,
            )
            .context("Open approved existing ZIP target")?;
            require_default_stream(&old)?;
            Some(old)
        }
        None => {
            crate::copy_to_new_file::require_vacant(&parent, target_name)?;
            None
        }
    };
    Ok(PreparedZipOutput {
        ancestors,
        parent,
        target: target_name.to_os_string(),
        previous,
    })
}

impl PreparedZipOutput {
    pub fn publish(
        self,
        plan: &ZipPlan,
        staging: &OsStr,
        retention: Option<&OsStr>,
        mut progress: impl FnMut(ZipProgress) -> anyhow::Result<()>,
        mut record: impl FnMut(TransferMilestone) -> anyhow::Result<()>,
    ) -> Result<(FileIdentity, Fingerprint), PublishError> {
        let _pinned_ancestors = self.ancestors;
        validate_publish_name(staging).map_err(PublishError::Staging)?;
        if staging == self.target.as_os_str() {
            return Err(PublishError::Staging(anyhow::anyhow!(
                "ZIP staging and target names must differ"
            )));
        }
        match (&self.previous, retention) {
            (Some(_), Some(name)) => {
                validate_publish_name(name).map_err(PublishError::Staging)?;
                if name == staging || name == self.target.as_os_str() {
                    return Err(PublishError::Staging(anyhow::anyhow!(
                        "ZIP retention name collides with another output"
                    )));
                }
                crate::copy_to_new_file::require_vacant(&self.parent, name)
                    .map_err(PublishError::Staging)?;
            }
            (Some(_), None) => {
                return Err(PublishError::Staging(anyhow::anyhow!(
                    "Replacement requires a retention name"
                )));
            }
            (None, Some(_)) => {
                return Err(PublishError::Staging(anyhow::anyhow!(
                    "Retention name supplied without an existing target"
                )));
            }
            (None, None) => {}
        }
        let mut stage = create_for_publish(&self.parent, staging).map_err(PublishError::Staging)?;
        if let Err(error) = super::write_zip(plan, &mut stage, |event| progress(event)) {
            return Err(clean_owned_stage(&stage, error));
        }
        let (id, fingerprint) = match identity(&stage)
            .and_then(|id| regular_fingerprint(&stage).map(|fingerprint| (id, fingerprint)))
        {
            Ok(result) => result,
            Err(error) => return Err(clean_owned_stage(&stage, error)),
        };
        record(TransferMilestone::Staged(id.clone())).map_err(PublishError::Recording)?;
        let completed = ZipProgress {
            completed_bytes: plan.total_bytes(),
            completed_files: plan.total_files(),
            total_bytes: plan.total_bytes(),
            total_files: plan.total_files(),
        };
        if let Err(error) = progress(completed) {
            return Err(clean_owned_stage(&stage, error));
        }
        if let Some(previous) = &self.previous {
            let retention = retention.ok_or_else(|| {
                PublishError::Staging(anyhow::anyhow!("Replacement requires a retention name"))
            })?;
            rename_relative(previous, &self.parent, retention)
                .context("Retain the approved ZIP target")
                .map_err(PublishError::Unconfirmed)?;
            record(TransferMilestone::PreviousTargetRetained).map_err(PublishError::Recording)?;
        }
        rename_relative(&stage, &self.parent, &self.target)
            .context("Publish ZIP without replacing the target")
            .map_err(|error| {
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|io| io.kind() == io::ErrorKind::AlreadyExists)
                }) {
                    PublishError::TargetOccupied(error)
                } else {
                    PublishError::Unconfirmed(error)
                }
            })?;
        record(TransferMilestone::Published(id.clone())).map_err(PublishError::Recording)?;
        Ok((id, fingerprint))
    }
}

fn clean_owned_stage(stage: &File, error: anyhow::Error) -> PublishError {
    match discard_owned(stage) {
        Ok(()) => PublishError::Staging(error),
        Err(cleanup) => PublishError::Unconfirmed(error.context(format!(
            "Could not confirm cleanup of ZIP staging file: {cleanup:#}"
        ))),
    }
}
