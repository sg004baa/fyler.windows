//! ZIP extraction Operation Host protocol.

#[cfg(not(windows))]
use std::io::{self, BufReader};
use std::io::{BufRead, Write};
use std::sync::atomic::AtomicBool;

use anyhow::ensure;
use fyler_core::report::{ApplyProgress, CommitReport};
use fyler_fsops::extract::{ExtractOp, ExtractPlan};

use super::{ProgressLink, Reply, exchange, read_request, send};
use crate::extract_job::{self, ExtractRun};

pub(crate) const ARGUMENT: &str = "--internal-extract-host";

pub(crate) fn apply(
    plan: &ExtractPlan,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(ApplyProgress<ExtractOp>) -> bool,
) -> ExtractRun {
    let mut request = match serde_json::to_vec(plan) {
        Ok(request) => request,
        Err(error) => {
            return extract_job::failure(
                plan,
                format!("Could not prepare extraction Host request: {error:#}"),
            );
        }
    };
    request.push(b'\n');
    if request.len() > super::MAX_REQUEST_BYTES {
        return extract_job::failure(
            plan,
            "The approved plan exceeds the Operation Host request limit".into(),
        );
    }
    let (result, status) = match exchange(ARGUMENT, &request, cancel, &mut on_progress) {
        Ok(result) => result,
        Err(error) => {
            return extract_job::failure(
                plan,
                format!("Could not start extraction Host: {error:#}"),
            );
        }
    };
    match (result, status) {
        (Ok(Reply::Rejected(reason)), Ok(true)) => extract_job::failure(plan, reason),
        (Ok(Reply::ExtractFinished { report, recovery }), Ok(true))
            if report.results.len() == plan.ops.len()
                && report
                    .results
                    .iter()
                    .zip(&plan.ops)
                    .all(|(result, op)| result.op == *op) =>
        {
            ExtractRun { report, recovery }
        }
        (Err(error), _) => unknown(format!("Extraction Host reply lost: {error:#}")),
        (_, Err(error)) => unknown(format!("Could not confirm extraction Host exit: {error}")),
        _ => unknown("Extraction Host stopped without a verified result".into()),
    }
}

fn unknown(message: String) -> ExtractRun {
    ExtractRun {
        report: CommitReport {
            results: Vec::new(),
            permission_denied: false,
        },
        recovery: Some(message),
    }
}

#[cfg(not(windows))]
pub(crate) fn run() -> anyhow::Result<()> {
    serve(BufReader::new(io::stdin()), &mut io::stdout().lock(), false)
}

pub(super) fn serve(
    mut input: impl BufRead,
    output: &mut impl Write,
    detached: bool,
) -> anyhow::Result<()> {
    let mut line = String::new();
    read_request(&mut input, &mut line)?;
    let plan: ExtractPlan = match serde_json::from_str(&line) {
        Ok(plan) => plan,
        Err(error) => return send(output, &Reply::<ExtractOp>::Rejected(format!("{error:#}"))),
    };
    if let Err(error) = validate_plan(&plan) {
        return send(output, &Reply::<ExtractOp>::Rejected(format!("{error:#}")));
    }

    let journal = match crate::undo_journal::UndoJournal::open() {
        Ok(journal) => journal,
        Err(error) => {
            return send(
                output,
                &Reply::<ExtractOp>::Rejected(format!(
                    "Could not open extraction recovery journal: {error:#}"
                )),
            );
        }
    };
    let mut link = ProgressLink::new(&mut input, output, detached);
    let cancel = AtomicBool::new(false);
    let mut link_error = None;
    let run = extract_job::run(Some(&journal), &plan, &cancel, detached, |event| {
        let result = match event {
            extract_job::ExtractEvent::Accepted(id) => link.accept::<ExtractOp>(id).map(|()| true),
            extract_job::ExtractEvent::Progress(progress) => link.progress(progress),
        };
        match result {
            Ok(proceed) => proceed,
            Err(error) => {
                link_error.get_or_insert(error);
                false
            }
        }
    });
    if let Some(error) = link_error {
        return Err(error);
    }
    link.reply(&Reply::ExtractFinished {
        report: run.report,
        recovery: run.recovery,
    })
}

fn validate_plan(plan: &ExtractPlan) -> anyhow::Result<()> {
    use std::path::Component;
    ensure!(
        plan.archive.is_absolute() && plan.dest_dir.is_absolute(),
        "Extraction paths must be absolute"
    );
    ensure!(
        !plan
            .archive
            .components()
            .any(|component| component == Component::ParentDir)
            && !plan
                .dest_dir
                .components()
                .any(|component| component == Component::ParentDir),
        "Extraction paths cannot contain parent references"
    );
    ensure!(
        plan.ops.iter().all(|operation| {
            operation.target.is_absolute()
                && !operation
                    .target
                    .components()
                    .any(|component| component == Component::ParentDir)
        }),
        "Extraction targets must be absolute and cannot contain parent references"
    );
    Ok(())
}
