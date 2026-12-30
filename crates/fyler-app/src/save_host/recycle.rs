//! A Recycle Bin job is an immutable list of Shell targets, not a request
//! to enumerate at execution time. The manifest is also the global Undo gate.

use std::{
    collections::HashSet,
    fs::File,
    io::{BufRead, BufReader, Write},
    path::Path,
};

use anyhow::{Context, ensure};
use fyler_core::undo::UndoTransaction;
use fyler_fsops::recycle::RecycleEntry;
use serde::{Deserialize, Serialize};

use crate::undo_journal::{self, UndoJournal};

const LOG: &str = "recycle-items.jsonl";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Action {
    Restore,
    Delete,
    Empty,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    action: Action,
    entries: Vec<RecycleEntry>,
}

impl Plan {
    #[cfg(any(test, target_env = "msvc"))]
    pub(crate) fn freeze(
        action: Action,
        rows: &[RecycleEntry],
        selected: &[usize],
    ) -> anyhow::Result<Self> {
        let entries = if action == Action::Empty {
            // Unfiltered snapshot, including rows outside the visible page.
            rows.to_vec()
        } else {
            selected
                .iter()
                .map(|&i| rows.get(i).cloned().context("Stale Recycle Bin selection"))
                .collect::<anyhow::Result<Vec<_>>>()?
        };
        let plan = Self { action, entries };
        plan.validate()?;
        Ok(plan)
    }

    #[cfg(all(windows, target_env = "msvc"))]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(target_env = "msvc")]
    pub(crate) fn review(&self) -> impl Iterator<Item = String> + '_ {
        self.entries.iter().map(|row| {
            format!(
                "{}  ·  deleted {}",
                row.original_parent.join(&row.name).display(),
                row.deleted_at.as_deref().unwrap_or("date unknown")
            )
        })
    }

    #[cfg(any(test, target_env = "msvc"))]
    pub(crate) fn confirmation(&self) -> String {
        let verb = match self.action {
            Action::Restore => "Restore selected items to original locations",
            Action::Delete => "Permanently delete selected items",
            Action::Empty => {
                "Permanently empty this Recycle Bin view (ALL rows, including filtered-out items)"
            }
        };
        format!("{verb}: {} item(s). Cannot be undone.", self.entries.len())
    }

    fn validate(&self) -> anyhow::Result<()> {
        ensure!(!self.entries.is_empty(), "No Recycle Bin items");
        let mut seen = HashSet::new();
        for entry in &self.entries {
            ensure!(
                !entry.shell_id().is_empty()
                    && !entry.shell_id().contains(&0)
                    && seen.insert(entry.shell_id()),
                "Invalid or duplicate Shell identity"
            );
            let name = Path::new(&entry.name);
            ensure!(
                entry.original_parent.is_absolute()
                    && !entry
                        .original_parent
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
                    && !entry.name.contains(['/', '\\', ':', '\0'])
                    && name.file_name() == Some(name.as_os_str()),
                "Invalid original path"
            );
        }
        Ok(())
    }

    #[cfg(windows)]
    fn validate_targets(&self) -> anyhow::Result<()> {
        self.validate()?;
        let protected = [
            crate::config::config_dir()?,
            crate::config::state_dir()?,
            undo_journal::undo_dir()?,
        ];
        for entry in &self.entries {
            ensure!(
                entry
                    .target
                    .as_ref()
                    .is_some_and(|target| target.matches(entry)),
                "Cannot verify all Recycle Bin identities. Refresh and review your selection."
            );
            let path = entry.original_parent.join(&entry.name);
            ensure!(
                !protected_path(&path, &protected),
                "Protected fyler data: {}",
                path.display()
            );
        }
        Ok(())
    }
}

#[cfg(any(windows, test))]
fn protected_path(path: &Path, roots: &[std::path::PathBuf]) -> bool {
    let path = path.to_string_lossy().to_lowercase();
    let path = Path::new(&path);
    path.components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with(".fyler-"))
        || roots.iter().any(|root| {
            let root = root.to_string_lossy().to_lowercase();
            let root = Path::new(&root);
            path.starts_with(root) || root.starts_with(path)
        })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Outcome {
    Purged,
    Restored,
    RestoredWithEvidence(Box<fyler_fsops::recycle::restore_evidence::RestoreEvidence>),
    Missing,
    Skipped(String),
    Rejected(String),
    Unknown(String),
    NotStarted,
}

impl Outcome {
    fn description(&self) -> String {
        if matches!(self, Self::RestoredWithEvidence(_)) {
            "Restored (identity evidence recorded)".into()
        } else {
            format!("{self:?}")
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Report {
    id: String,
    outcomes: Vec<Outcome>,
    #[serde(default)]
    witnessed_restores: usize,
}

#[cfg(any(test, all(windows, target_env = "msvc")))]
pub(crate) struct JobResult {
    pub(crate) lines: Vec<String>,
    pub(crate) all_succeeded: bool,
    pub(crate) changed_paths: Vec<std::path::PathBuf>,
}

impl Report {
    #[cfg(any(test, all(windows, target_env = "msvc")))]
    fn job_result(&self, plan: &Plan) -> JobResult {
        let all_succeeded = !self.outcomes.is_empty()
            && self.outcomes.len() == plan.entries.len()
            && self.outcomes.iter().all(|outcome| match plan.action {
                Action::Restore => matches!(
                    outcome,
                    Outcome::Restored | Outcome::RestoredWithEvidence(_)
                ),
                Action::Delete | Action::Empty => matches!(outcome, Outcome::Purged),
            });
        JobResult {
            lines: self.lines(plan),
            all_succeeded,
            changed_paths: plan
                .entries
                .iter()
                .zip(&self.outcomes)
                .filter(|(_, outcome)| {
                    matches!(
                        outcome,
                        Outcome::Restored | Outcome::RestoredWithEvidence(_)
                    )
                })
                .map(|(entry, _)| entry.original_parent.join(&entry.name))
                .collect(),
        }
    }

    #[cfg(any(test, target_env = "msvc"))]
    pub(crate) fn lines(&self, plan: &Plan) -> Vec<String> {
        let mut lines = vec![format!("Recycle Bin job {}", self.id)];
        if self
            .outcomes
            .iter()
            .any(|o| matches!(o, Outcome::Unknown(_)))
        {
            lines.push("Result unknown. Review recovery before Undo or further changes. Do not retry automatically.".into());
        }
        if plan.action == Action::Restore {
            lines.push(format!(
                "Recycle Bin restores do not enter the file Undo stack. Exact evidence saved for {} item(s).",
                self.witnessed_restores
            ));
        }
        lines.extend(
            plan.entries
                .iter()
                .zip(&self.outcomes)
                .map(|(row, status)| {
                    format!(
                        "{}: {}",
                        status.description(),
                        row.original_parent.join(&row.name).display()
                    )
                }),
        );
        lines
    }
}

#[derive(Serialize, Deserialize)]
enum Record {
    Started(usize),
    Finished(usize, Outcome),
}

fn append(log: &mut File, value: &impl Serialize) -> anyhow::Result<()> {
    serde_json::to_writer(&mut *log, value)?;
    log.write_all(b"\n")?;
    log.sync_all()?;
    Ok(())
}

fn run(
    journal: &UndoJournal,
    plan: &Plan,
    mut before: impl FnMut(&str, usize) -> anyhow::Result<bool>,
    mut apply: impl FnMut(&RecycleEntry) -> Outcome,
) -> anyhow::Result<Report> {
    plan.validate()?;
    let _lock = journal.lock_save_host()?;
    ensure!(
        !journal.has_pending_recovery()?,
        "Review pending recovery before changing the Recycle Bin"
    );
    let id = undo_journal::new_transaction_id();
    let root = &plan.entries[0].original_parent;
    let dir = journal.begin(&id, root)?;
    let mut log = File::create_new(dir.join(LOG))?;
    append(&mut log, plan)?;
    let mut outcomes = Vec::with_capacity(plan.entries.len());
    let mut stopped = false;
    let mut unknown = false;
    let mut witnessed_restores = 0;
    for (index, entry) in plan.entries.iter().enumerate() {
        let mut result = if stopped || !before(&id, index)? {
            stopped = true;
            Outcome::NotStarted
        } else {
            append(&mut log, &Record::Started(index))?;
            apply(entry)
        };
        if let Outcome::RestoredWithEvidence(evidence) = &result {
            let witness_matches = plan.action == Action::Restore
                && evidence.names(&entry.original_parent.join(&entry.name), entry.shell_id());
            #[cfg(windows)]
            let witness_matches = witness_matches
                && entry
                    .target
                    .as_ref()
                    .is_some_and(|target| target.attests_restore(evidence));
            if witness_matches {
                witnessed_restores += 1;
            } else {
                result = Outcome::Unknown(
                    "Restore result did not match the approved Shell object".into(),
                );
            }
        }
        stopped |= matches!(result, Outcome::Rejected(_) | Outcome::Unknown(_));
        unknown |= matches!(result, Outcome::Unknown(_));
        append(&mut log, &Record::Finished(index, result.clone()))?;
        // A receipt can contain a long private Shell identifier. The
        // durable journal owns it; do not copy it into the GUI job frame.
        outcomes.push(match result {
            Outcome::RestoredWithEvidence(_) => Outcome::Restored,
            other => other,
        });
    }
    if !unknown {
        // These Recycle Bin operations are deliberately non-Undo. A
        // committed empty step list preserves the forward receipt and lets
        // the older supported file operations remain eligible for Undo.
        journal.commit(&UndoTransaction {
            id: id.clone(),
            root: root.clone(),
            steps: vec![],
            backup_dir: None,
        })?;
    }
    journal.record_host_stopped(&id, unknown)?;
    Ok(Report {
        id,
        outcomes,
        witnessed_restores,
    })
}

pub(crate) fn recovery_descriptions(dir: &Path) -> Vec<String> {
    let file = match File::open(dir.join(LOG)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return vec![],
        Err(error) => return vec![format!("Cannot open Recycle Bin log: {error}")],
    };
    let read = || -> anyhow::Result<Vec<String>> {
        let mut lines = BufReader::new(file).lines();
        let plan: Plan = serde_json::from_str(&lines.next().context("Missing Recycle Bin plan")??)?;
        let mut states = vec!["Not started".to_string(); plan.entries.len()];
        for line in lines {
            let (i, status) = match serde_json::from_str::<Record>(&line?)? {
                Record::Started(i) => (i, "Result unknown; inspect before retrying".into()),
                Record::Finished(i, result) => (i, result.description()),
            };
            *states.get_mut(i).context("Bad Recycle Bin record index")? = status;
        }
        Ok(plan
            .entries
            .iter()
            .zip(states)
            .map(|(row, status)| {
                format!(
                    "Recycle Bin {:?} · {status}: {} [{}]",
                    plan.action,
                    row.original_parent.join(&row.name).display(),
                    row.deleted_at.as_deref().unwrap_or("date unavailable")
                )
            })
            .collect())
    };
    read().unwrap_or_else(|e| {
        vec![format!(
            "Recycle Bin result unknown. Preserve the original record: {e:#}"
        )]
    })
}

#[cfg(windows)]
pub(super) const ARGUMENT: &str = "--internal-recycle-host";

#[cfg(windows)]
pub(super) fn serve(mut input: impl BufRead, output: &mut impl Write) -> anyhow::Result<()> {
    use super::{ProgressLink, Reply};
    use fyler_core::report::ApplyProgress;
    use fyler_fsops::recycle::purge::{self, PurgeOutcome, RestoreOutcome};
    let mut line = String::new();
    super::read_request(&mut input, &mut line)?;
    let prepared = (|| -> anyhow::Result<_> {
        let plan: Plan = serde_json::from_str(&line)?;
        plan.validate_targets()?;
        Ok((UndoJournal::open()?, plan))
    })();
    let (journal, plan) = match prepared {
        Ok(pair) => pair,
        Err(e) => return super::send(output, &Reply::<usize>::Rejected(format!("{e:#}"))),
    };
    // Do not carry on with irreversible changes after losing the GUI.
    let mut link = ProgressLink::new(&mut input, output, true);
    let result = run(
        &journal,
        &plan,
        |id, index| {
            if index == 0 {
                link.accept::<usize>(id)?;
            }
            let requested = link.progress(ApplyProgress {
                completed: index,
                total: plan.entries.len(),
                current: Some(index),
            })?;
            Ok(requested && link.connected)
        },
        |row| {
            let Some(target) = &row.target else {
                return Outcome::Rejected("Missing Shell target".into());
            };
            if plan.action == Action::Restore {
                match purge::restore_approved(target) {
                    RestoreOutcome::Restored => Outcome::Restored,
                    RestoreOutcome::RestoredWithEvidence(evidence) => {
                        Outcome::RestoredWithEvidence(evidence)
                    }
                    RestoreOutcome::Missing => Outcome::Missing,
                    RestoreOutcome::Skipped(e) => Outcome::Skipped(e),
                    RestoreOutcome::Rejected(e) => Outcome::Rejected(e),
                    RestoreOutcome::Unknown(e) => Outcome::Unknown(e),
                }
            } else {
                match purge::purge_approved(target) {
                    PurgeOutcome::Purged => Outcome::Purged,
                    PurgeOutcome::Missing => Outcome::Missing,
                    PurgeOutcome::Rejected(e) => Outcome::Rejected(e),
                    PurgeOutcome::Unknown(e) => Outcome::Unknown(e),
                }
            }
        },
    );
    match result {
        Ok(report) => link.reply(&Reply::<usize>::RecycleFinished(report)),
        Err(e) => link.reply(&Reply::<usize>::RecoveryRequired(format!("{e:#}"))),
    }
}

#[cfg(all(windows, target_env = "msvc"))]
pub(crate) fn execute(
    plan: &Plan,
    cancel: &std::sync::atomic::AtomicBool,
    mut progress: impl FnMut(usize, usize),
) -> anyhow::Result<JobResult> {
    use super::Reply;
    plan.validate_targets()?;
    let mut request = serde_json::to_vec(plan)?;
    request.push(b'\n');
    let (result, status) = super::exchange::<usize>(ARGUMENT, &request, cancel, |item| {
        let valid = item.total == plan.entries.len()
            && item.completed <= item.total
            && item.current == Some(item.completed);
        if valid {
            progress(item.completed, item.total);
        }
        valid
    })?;
    ensure!(
        status?,
        "Could not confirm Recycle Bin job completion. Check recovery before retrying."
    );
    match result.context("Lost Operation Host reply. Review recovery before retrying")? {
        Reply::RecycleFinished(report) if report.outcomes.len() == plan.entries.len() => {
            Ok(report.job_result(plan))
        }
        Reply::Rejected(e) => anyhow::bail!(e),
        Reply::RecoveryRequired(e) => anyhow::bail!("Check recovery before retrying: {e}"),
        _ => anyhow::bail!("Unverified Recycle Bin result. Check recovery before retrying."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_successful_recycle_outcomes_get_a_nonmodal_report() {
        let fixture = tempfile::tempdir().unwrap();
        let plan = Plan::freeze(Action::Restore, &[row(fixture.path(), 1)], &[0]).unwrap();
        let report = |outcomes| Report {
            id: "generated".into(),
            outcomes,
            witnessed_restores: 0,
        };
        assert!(
            report(vec![Outcome::Restored])
                .job_result(&plan)
                .all_succeeded
        );
        for outcome in [
            Outcome::Missing,
            Outcome::Skipped("Destination unavailable".into()),
            Outcome::Rejected("Identity changed".into()),
            Outcome::Unknown("Lost reply".into()),
            Outcome::NotStarted,
            Outcome::Purged,
        ] {
            let result = report(vec![outcome]).job_result(&plan);
            assert!(!result.all_succeeded);
            assert!(result.changed_paths.is_empty());
            assert!(result.lines.iter().any(|line| line.contains("同名.txt")));
        }
        assert!(!report(vec![]).job_result(&plan).all_succeeded);
        let purge = Plan::freeze(Action::Delete, &[row(fixture.path(), 2)], &[0]).unwrap();
        assert!(
            report(vec![Outcome::Purged])
                .job_result(&purge)
                .all_succeeded
        );
    }

    fn row(root: &Path, id: u16) -> RecycleEntry {
        serde_json::from_value(serde_json::json!({
            "name":"同名.txt", "original_parent":root, "deleted_at":null,
            "size_bytes": 15, "kind":null, "identity":[id]
        }))
        .unwrap()
    }

    #[test]
    fn empty_freezes_all_rows_before_confirmation_not_just_the_filter() {
        let dir = tempfile::tempdir().unwrap();
        let journal = UndoJournal::at_dir(dir.path().into());
        let mut rows = vec![row(dir.path(), 1), row(dir.path(), 2)];
        let frozen = Plan::freeze(Action::Empty, &rows, &[0]).unwrap();
        assert!(frozen.confirmation().contains("including filtered-out"));
        assert!(frozen.confirmation().contains("2 item(s)"));
        assert!(!frozen.confirmation().contains("bytes"));
        rows.push(row(dir.path(), 3)); // arrived during confirmation
        let wire = serde_json::to_vec(&frozen).unwrap();
        rows.push(row(dir.path(), 4)); // arrived while waiting for Host
        let plan = serde_json::from_slice(&wire).unwrap();
        let report = run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |target| {
                rows.retain(|row| row.shell_id() != target.shell_id());
                Outcome::Purged
            },
        )
        .unwrap();
        assert_eq!(report.outcomes, [Outcome::Purged, Outcome::Purged]);
        assert_eq!(
            rows.iter().map(|row| row.shell_id()[0]).collect::<Vec<_>>(),
            [3, 4]
        );
        assert_eq!(report.lines(&plan).len(), 3);
        assert!(journal.scan_on_startup().unwrap().is_empty());
    }

    #[test]
    fn permanent_delete_skips_known_receipt_but_an_unknown_stops_undo_and_next_job() {
        use fyler_core::undo::{Fingerprint, UndoStep};
        let dir = tempfile::tempdir().unwrap();
        let journal = UndoJournal::at_dir(dir.path().into());
        let root = dir.path();
        let prior = UndoTransaction {
            id: "prior".into(),
            root: root.into(),
            backup_dir: None,
            steps: vec![UndoStep::RemoveCreated {
                path: root.join("prior"),
                identity: None,
                post: Fingerprint {
                    kind: fyler_core::tree::EntryKind::File,
                    size: Some(1),
                    mtime: None,
                    link_target: None,
                },
            }],
        };
        journal.begin(&prior.id, root).unwrap();
        journal.commit(&prior).unwrap();
        let rows = [row(root, 1), row(root, 2)];
        let plan = Plan::freeze(Action::Delete, &rows, &[1]).unwrap();
        let report = run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |target| {
                assert_eq!(target.shell_id(), [2]);
                Outcome::Purged
            },
        )
        .unwrap();
        assert_eq!(report.outcomes, [Outcome::Purged]);
        assert_eq!(journal.latest_for_root(root).unwrap(), Some(prior.clone()));
        let plan = Plan::freeze(Action::Delete, &rows, &[0, 1]).unwrap();
        let report = run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |_| Outcome::Unknown("lost callback".into()),
        )
        .unwrap();
        assert_eq!(report.outcomes[1], Outcome::NotStarted);
        let reopened = UndoJournal::at_dir(root.into());
        assert!(reopened.begin_undo(&prior).is_err());
        assert!(reopened.latest_for_root(root).is_err());
        assert!(run(&reopened, &plan, |_, _| Ok(true), |_| panic!("no replay")).is_err());
        let pending = reopened.scan_on_startup().unwrap();
        assert_eq!(pending.len(), 1);
        let text = crate::undo_format::recovery_descriptions(&pending).join("\n");
        assert!(text.contains("lost callback") && text.contains("NotStarted"));
    }

    #[test]
    fn cancellation_and_missing_rows_never_expand_the_scope() {
        let dir = tempfile::tempdir().unwrap();
        let journal = UndoJournal::at_dir(dir.path().into());
        let rows = [row(dir.path(), 1), row(dir.path(), 2), row(dir.path(), 3)];
        let plan = Plan::freeze(Action::Restore, &rows, &[0, 1, 2]).unwrap();
        let result = run(
            &journal,
            &plan,
            |_, i| Ok(i < 2),
            |row| match row.shell_id()[0] {
                1 => Outcome::Missing,
                2 => Outcome::Restored,
                _ => panic!("cancelled"),
            },
        )
        .unwrap();
        assert_eq!(
            result.outcomes,
            [Outcome::Missing, Outcome::Restored, Outcome::NotStarted]
        );
        assert!(Plan::freeze(Action::Delete, &rows, &[0, 0]).is_err());
        assert!(Plan::freeze(Action::Delete, &rows, &[3]).is_err());
        assert!(Plan::freeze(Action::Delete, &rows, &[]).is_err());
        assert!(protected_path(
            &dir.path().join("bin/.fyler-01.previous"),
            &[]
        ));
        assert!(protected_path(
            &dir.path().join("STATE/undo/old"),
            &[dir.path().join("state")]
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn forward_restore_evidence_is_synced_without_creating_an_undo_step() -> anyhow::Result<()> {
        let logs = tempfile::tempdir()?;
        let generated = tempfile::tempdir()?;
        let parent = generated.path();
        let path = parent.join("同名.txt");
        std::fs::write(&path, b"restored fixture; never a live Shell item")?;
        let parent_id = fyler_fsops::identity::capture_move_parent(parent)?;
        let (file_id, post) = fyler_fsops::identity::observe_move_file(&path)?.unwrap();
        let receipt: fyler_fsops::recycle::restore_evidence::RestoreEvidence =
            serde_json::from_value(serde_json::json!({
                "original":path,"parent_id":parent_id,"file_id":file_id,"post":post,
                "volume":parent,"shell_id":[172]
            }))?;
        let journal = UndoJournal::at_dir(logs.path().into());
        let plan = Plan::freeze(Action::Restore, &[row(parent, 172)], &[0])?;
        let report = run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |_| Outcome::RestoredWithEvidence(Box::new(receipt.clone())),
        )?;
        assert_eq!(report.outcomes, [Outcome::Restored]);
        assert!(
            report
                .lines(&plan)
                .iter()
                .any(|line| line.contains("do not enter the file Undo stack"))
        );
        let folder = logs.path().join(&report.id);
        let log = std::fs::read_to_string(folder.join(LOG))?;
        let last: Record = serde_json::from_str(
            log.lines()
                .last()
                .context("No result in restore evidence fixture")?,
        )?;
        assert!(
            matches!(last,Record::Finished(0,Outcome::RestoredWithEvidence(saved)) if *saved==receipt)
        );
        assert!(journal.latest_for_root(parent)?.is_none());
        assert!(journal.scan_on_startup()?.is_empty());
        assert!(path.is_file());
        Ok(())
    }

    #[test]
    fn completed_restore_passes_through_but_unconfirmed_restore_blocks_older_undo()
    -> anyhow::Result<()> {
        use fyler_core::{
            tree::EntryKind,
            undo::{Fingerprint, UndoStep},
        };
        let owned = tempfile::tempdir()?;
        let generated = tempfile::tempdir()?;
        let root = generated.path();
        let journal = UndoJournal::at_dir(owned.path().into());
        let prior = UndoTransaction {
            id: "previous-file-operation".into(),
            root: root.into(),
            backup_dir: None,
            steps: vec![UndoStep::RemoveCreated {
                path: root.join("ordinary-file.txt"),
                identity: None,
                post: Fingerprint {
                    kind: EntryKind::File,
                    size: Some(1),
                    mtime: None,
                    link_target: None,
                },
            }],
        };
        journal.begin(&prior.id, root)?;
        journal.commit(&prior)?;
        let rows = [row(root, 10), row(root, 11)];
        let plan = Plan::freeze(Action::Restore, &rows, &[0, 1])?;

        let result = run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |entry| {
                if entry.shell_id() == [10] {
                    Outcome::Restored
                } else {
                    Outcome::Missing
                }
            },
        )?;
        assert_eq!(result.outcomes, [Outcome::Restored, Outcome::Missing]);
        let reopened = UndoJournal::at_dir(owned.path().into());
        assert_eq!(reopened.latest_for_root(root)?, Some(prior.clone()));
        assert!(reopened.scan_on_startup()?.is_empty());

        let blocker = run(
            &reopened,
            &plan,
            |_, _| Ok(true),
            |_| Outcome::Unknown("Shell stopped without a confirmed restore result".into()),
        )?;
        assert!(matches!(
            blocker.outcomes.as_slice(),
            [Outcome::Unknown(_), Outcome::NotStarted]
        ));
        let reopened = UndoJournal::at_dir(owned.path().into());
        assert!(reopened.latest_for_root(root).is_err());
        assert!(reopened.begin_undo(&prior).is_err());
        assert!(
            run(
                &reopened,
                &plan,
                |_, _| panic!("no replay or new action"),
                |_| unreachable!()
            )
            .is_err()
        );
        let pending = reopened.scan_on_startup()?;
        assert_eq!(pending.len(), 1);
        assert!(
            recovery_descriptions(&pending[0].dir)
                .join("\n")
                .contains("without a confirmed restore result")
        );
        Ok(())
    }

    #[test]
    fn known_restore_collision_skips_only_the_colliding_frozen_row() -> anyhow::Result<()> {
        let fixture = tempfile::tempdir()?;
        let rows = [row(fixture.path(), 1), row(fixture.path(), 2)];
        let journal = UndoJournal::at_dir(fixture.path().to_owned());
        let plan = Plan::freeze(Action::Restore, &rows, &[0, 1])?;
        let result = run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |row| match row.shell_id()[0] {
                1 => Outcome::Skipped("Original name occupied".into()),
                2 => Outcome::Restored,
                _ => unreachable!(),
            },
        )?;
        assert_eq!(
            result.outcomes,
            [
                Outcome::Skipped("Original name occupied".into()),
                Outcome::Restored
            ]
        );
        assert!(journal.scan_on_startup()?.is_empty());
        Ok(())
    }

    #[test]
    fn unrestorable_parent_skips_one_row_with_reason_and_original_path() -> anyhow::Result<()> {
        let fixture = tempfile::tempdir()?;
        let missing = fixture.path().join("missing-parent");
        let unverified = fixture.path().join("unverified-parent");
        let eligible = fixture.path().join("eligible-parent");
        std::fs::create_dir(&eligible)?;
        let rows = [row(&missing, 1), row(&unverified, 2), row(&eligible, 3)];
        let journal_root = fixture.path().join("journal");
        std::fs::create_dir(&journal_root)?;
        let journal = UndoJournal::at_dir(journal_root.clone());
        let plan = Plan::freeze(Action::Restore, &rows, &[0, 1, 2])?;
        let reasons = [
            "Original directory is missing",
            "Could not verify the original directory or volume",
        ];
        let mut visited = vec![];
        let result = run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |entry| {
                let id = entry.shell_id()[0];
                visited.push(id);
                match id {
                    1 | 2 => Outcome::Skipped(reasons[usize::from(id - 1)].into()),
                    3 => Outcome::Restored,
                    _ => unreachable!(),
                }
            },
        )?;
        assert_eq!(visited, [1, 2, 3]);
        assert_eq!(result.outcomes[2], Outcome::Restored);
        let lines = result.lines(&plan);
        let receipt = recovery_descriptions(&journal_root.join(&result.id));
        for ((path, reason), outcome) in [missing.clone(), unverified]
            .iter()
            .zip(reasons)
            .zip(&result.outcomes)
        {
            assert_eq!(*outcome, Outcome::Skipped(reason.into()));
            let original = path.join("同名.txt");
            let display = original.display().to_string();
            for report in [&lines, &receipt] {
                assert!(
                    report
                        .iter()
                        .any(|line| line.contains(reason) && line.contains(&display))
                );
            }
        }
        assert!(!missing.exists());
        assert!(journal.scan_on_startup()?.is_empty());
        Ok(())
    }

    #[test]
    fn interrupted_callback_leaves_a_started_receipt_and_blocks_replay() {
        let dir = tempfile::tempdir().unwrap();
        let journal = UndoJournal::at_dir(dir.path().into());
        let plan = Plan::freeze(Action::Delete, &[row(dir.path(), 1)], &[0]).unwrap();
        // Persist exactly what a new process sees after the old Host died
        // between the pre-mutation sync and its result receipt.
        let tx = journal.begin("interrupted", dir.path()).unwrap();
        let mut file = File::create_new(tx.join(LOG)).unwrap();
        append(&mut file, &plan).unwrap();
        append(&mut file, &Record::Started(0)).unwrap();
        drop(file);
        let pending = journal.scan_on_startup().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(recovery_descriptions(&pending[0].dir)[0].contains("unknown"));
        assert!(run(&journal, &plan, |_, _| Ok(true), |_| panic!("no replay")).is_err());
    }
}
