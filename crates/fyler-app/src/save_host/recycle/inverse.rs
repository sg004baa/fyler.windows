//! Generated-only exact restore inverse protocol. The production Host must
//! not construct an inverse plan until it has a native identity-bound,
//! recycle-only backend. No path-only or permanent-delete fallback lives here.
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use fyler_fsops::recycle::restore_evidence::RestoreEvidence;
use serde::{Deserialize, Serialize};

use super::{Action, LOG, Outcome, Plan, Record, UndoJournal, append, undo_journal};
use crate::undo_journal::JournalState;

const INVERSE: &str = "recycle-inverse.jsonl";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Review {
    forward: String,
    rows: Vec<(usize, RestoreEvidence)>,
}

impl Review {
    // Read the Host's *committed* forward log, never a client-supplied
    // receipt or a similarly named item. An index is the frozen plan row.
    fn read(journal: &UndoJournal, id: &str, selected: &[usize]) -> Result<Self> {
        let (entry, result) = journal.host_status(id)?.context("No such restore job")?;
        ensure!(
            entry.state == JournalState::Committed && result == "finished",
            "Restore result is not a committed Host record"
        );
        let log = entry.dir.join(LOG);
        ensure!(
            fs::symlink_metadata(&log)?.is_file(),
            "Invalid restore receipt log"
        );
        let mut lines = BufReader::new(File::open(log)?).lines();
        let plan: Plan = serde_json::from_str(&lines.next().context("Expected forward plan")??)?;
        plan.validate()?;
        ensure!(
            plan.action == Action::Restore,
            "Only an approved restore can be reversed"
        );
        let mut matched = std::collections::BTreeMap::new();
        let mut selected_set = std::collections::BTreeSet::new();
        ensure!(
            !selected.is_empty()
                && selected
                    .iter()
                    .all(|i| *i < plan.entries.len() && selected_set.insert(*i)),
            "Duplicate, missing, or stale restore row"
        );
        let mut next = 0;
        let mut started = false;
        for line in lines {
            let record: Record = serde_json::from_str(&line?)?;
            match record {
                Record::Started(i) if i == next && !started => started = true,
                Record::Finished(i, outcome) if i == next && i < plan.entries.len() => {
                    ensure!(
                        started != matches!(outcome, Outcome::NotStarted)
                            && !matches!(outcome, Outcome::Unknown(_)),
                        "Restore WAL contains an unconfirmed outcome"
                    );
                    if selected_set.contains(&i) {
                        let Outcome::RestoredWithEvidence(receipt) = outcome else {
                            anyhow::bail!("No exact restore proof for selected item");
                        };
                        let row = &plan.entries[i];
                        ensure!(
                            receipt.names(&row.original_parent.join(&row.name), row.shell_id()),
                            "Restore evidence is not for the approved item"
                        );
                        ensure!(
                            !entry.dir.join(once(i)).try_exists()?,
                            "Restore already compensated or requires review"
                        );
                        receipt.validate()?;
                        matched.insert(i, *receipt);
                    }
                    started = false;
                    next += 1;
                }
                _ => anyhow::bail!("Restore WAL order is invalid"),
            }
        }
        ensure!(
            !started && next == plan.entries.len() && matched.len() == selected.len(),
            "Restore WAL is incomplete"
        );
        // LIFO for rows belonging to a single forward job.
        Ok(Self {
            forward: id.to_owned(),
            rows: matched.into_iter().rev().collect(),
        })
    }
}

#[derive(Serialize, Deserialize)]
enum Event {
    Planned(Review),
    Started(usize),
    Returned(usize, RecycledReceipt),
    Unknown(usize),
}

/// Generated backend receipt. A future native adapter must construct this
/// only from an exact, positively identified returned Shell item, not from
/// the original path disappearing.
#[derive(Serialize, Deserialize)]
struct RecycledReceipt {
    original: PathBuf,
    shell_id: Vec<u16>,
}

fn once(index: usize) -> String {
    format!("restore-compensation-{index:04}.started")
}

fn execute(
    journal: &UndoJournal,
    approved: &Review,
    mut proceed: impl FnMut() -> bool,
    mut recycle_exact: impl FnMut(&RestoreEvidence) -> Result<RecycledReceipt>,
) -> Result<Vec<usize>> {
    let _lock = journal.lock_save_host()?;
    ensure!(
        !journal.has_pending_recovery()?,
        "Review pending recovery before reversing a restore"
    );
    let selected = approved.rows.iter().map(|(i, _)| *i).collect::<Vec<_>>();
    let actual = Review::read(journal, &approved.forward, &selected)?;
    ensure!(
        actual == *approved,
        "Restore selection changed since approval"
    );
    let (forward, _) = journal
        .host_status(&actual.forward)?
        .context("Missing forward receipt")?;
    let first = actual.rows[0]
        .1
        .original()
        .parent()
        .context("Missing original parent")?;
    let id = undo_journal::new_transaction_id();
    let dir = journal.begin(&id, first)?;
    let mut log = File::create_new(dir.join(INVERSE))?;
    append(&mut log, &Event::Planned(actual.clone()))?;
    let mut done = Vec::new();
    for (index, witness) in &actual.rows {
        if !proceed() {
            break;
        }
        witness.validate()?;
        // Consume the authorization before the backend can touch data.
        // Even after archived recovery an interrupted operation cannot replay.
        let mut marker = File::create_new(forward.dir.join(once(*index)))?;
        use std::io::Write;
        marker.write_all(id.as_bytes())?;
        marker.sync_all()?;
        append(&mut log, &Event::Started(*index))?;
        match recycle_exact(witness) {
            Ok(receipt)
                if receipt.original == witness.original()
                    && !receipt.shell_id.is_empty()
                    && receipt.shell_id.len() <= 8192
                    && !receipt.shell_id.contains(&0) =>
            {
                append(&mut log, &Event::Returned(*index, receipt))?;
                done.push(*index);
            }
            _ => {
                append(&mut log, &Event::Unknown(*index))?;
                journal.record_host_stopped(&id, true)?;
                anyhow::bail!("Restore compensation result unknown; review recovery, do not retry");
            }
        }
    }
    journal.commit(&fyler_core::undo::UndoTransaction {
        id: id.clone(),
        root: first.to_owned(),
        steps: vec![],
        backup_dir: None,
    })?;
    journal.record_host_stopped(&id, false)?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::save_host::recycle::tests::row;

    fn witnessed(dir: &std::path::Path, id: u16) -> Result<RestoreEvidence> {
        let file = dir.join("同名.txt");
        fs::write(&file, "synthetic restored ordinary file")?;
        let (identity, post) = fyler_fsops::identity::observe_move_file(&file)?.unwrap();
        Ok(serde_json::from_value(serde_json::json!({
            "original": file, "parent_id": fyler_fsops::identity::capture_move_parent(dir)?,
            "file_id": identity, "post": post, "volume": dir, "shell_id": [id]
        }))?)
    }

    #[test]
    fn review_uses_exact_durable_receipt_and_second_execution_cannot_replay() -> Result<()> {
        let owned = tempfile::tempdir()?;
        let generated = tempfile::tempdir()?;
        let parked = generated.path().join("generated_returned");
        let evidence = witnessed(generated.path(), 15)?;
        let rows = vec![row(generated.path(), 15), row(generated.path(), 16)];
        let plan = Plan::freeze(Action::Restore, &rows, &[0, 1])?;
        let journal = UndoJournal::at_dir(owned.path().to_owned());
        let result = super::super::run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |row| {
                if row.shell_id() == [15] {
                    Outcome::RestoredWithEvidence(Box::new(evidence.clone()))
                } else {
                    Outcome::Missing
                }
            },
        )?;
        assert!(Review::read(&journal, &result.id, &[1]).is_err());
        assert!(Review::read(&journal, &result.id, &[0, 0]).is_err());
        let review = Review::read(&journal, &result.id, &[0])?;
        assert!(execute(&journal, &review, || false, |_| unreachable!())?.is_empty());
        let unrelated = generated.path().join("unrelated");
        fs::write(&unrelated, "must not move")?;
        let mut altered = review.clone();
        altered.rows.push(altered.rows[0].clone());
        assert!(execute(&journal, &altered, || true, |_| unreachable!()).is_err());
        assert_eq!(
            execute(
                &journal,
                &review,
                || true,
                |approved| {
                    // Test-only move inside a disposable root, not an OS trash call.
                    fs::rename(approved.original(), &parked)?;
                    Ok(RecycledReceipt {
                        original: approved.original().to_owned(),
                        shell_id: vec![16],
                    })
                }
            )?,
            [0]
        );
        assert_eq!(
            fs::read_to_string(&parked)?,
            "synthetic restored ordinary file"
        );
        assert_eq!(fs::read_to_string(&unrelated)?, "must not move");
        assert!(execute(&journal, &review, || true, |_| unreachable!()).is_err());
        assert!(journal.scan_on_startup()?.is_empty());
        Ok(())
    }

    #[test]
    fn interrupted_or_unproven_receipt_never_becomes_success_or_retry() -> Result<()> {
        let owned = tempfile::tempdir()?;
        let generated = tempfile::tempdir()?;
        let evidence = witnessed(generated.path(), 15)?;
        let plan = Plan::freeze(Action::Restore, &[row(generated.path(), 15)], &[0])?;
        let journal = UndoJournal::at_dir(owned.path().to_owned());
        let result = super::super::run(
            &journal,
            &plan,
            |_, _| Ok(true),
            |_| Outcome::RestoredWithEvidence(Box::new(evidence.clone())),
        )?;
        let review = Review::read(&journal, &result.id, &[0])?;
        assert!(
            execute(
                &journal,
                &review,
                || true,
                |r| Ok(RecycledReceipt {
                    original: r.original().to_owned(),
                    shell_id: vec![]
                })
            )
            .is_err()
        );
        let pending = journal.scan_on_startup()?;
        assert_eq!(pending.len(), 1);
        journal.archive_recovery(&pending)?;
        assert!(execute(&journal, &review, || true, |_| unreachable!()).is_err());
        assert!(evidence.original().is_file());
        Ok(())
    }
}
