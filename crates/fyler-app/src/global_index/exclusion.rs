//! Durable, lexical masks attached to verified index scopes. A replacement
//! file at the same excluded path remains excluded on the admitted device.
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, ensure};
use fyler_fsops::index_io::{self, IndexRoot};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Rule {
    pub(super) scope: IndexRoot,
    pub(super) path: PathBuf,
}
impl Rule {
    pub(super) fn admit(path: PathBuf, roots: &[IndexRoot]) -> Result<Self> {
        let scope = roots
            .iter()
            .filter(|root| index_io::within_path(&path, &root.path))
            .max_by_key(|root| root.path.components().count())
            .context("The exclusion must be within an admitted index scope")?;
        ensure!(
            index_io::valid_exclusion_target(scope, &path),
            "Exclusion target is unavailable or redirected"
        );
        Ok(Self {
            scope: scope.clone(),
            path,
        })
    }

    pub(super) fn overlaps(&self, source: &IndexRoot) -> bool {
        let related = index_io::within_path(&self.path, &source.path)
            || index_io::within_path(&source.path, &self.path);
        if !related {
            return false;
        }
        let same_root = index_io::within_path(&self.scope.path, &source.path)
            && index_io::within_path(&source.path, &self.scope.path);
        if same_root {
            return self.scope == *source;
        }
        // Apply an exclusion through overlapping registrations on the same
        // volume. For UNC paths, require the common UNC ancestry as well as
        // the same volume identity; unrelated shares are not wildcard masks.
        self.scope.volume == source.volume && self.scope.identity.volume == source.identity.volume
    }
}

#[derive(Clone, Default)]
pub(super) struct Policy(Arc<AtomicU64>);
impl Policy {
    pub(super) fn invalidate(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    pub(super) fn lease(&self) -> PolicyLease {
        PolicyLease {
            policy: self.clone(),
            revision: self.0.load(Ordering::Acquire),
        }
    }
}
#[derive(Clone)]
pub(super) struct PolicyLease {
    policy: Policy,
    revision: u64,
}
impl PolicyLease {
    pub(super) fn fresh(&self) -> bool {
        self.policy.0.load(Ordering::Acquire) == self.revision
    }
}
