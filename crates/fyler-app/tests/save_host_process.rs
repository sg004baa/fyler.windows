use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use fyler_core::id::EntryId;
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{CommitReport, OpOutcome};
use fyler_core::tree::EntryKind;
use fyler_core::undo::UndoTransaction;
use fyler_fsops::identity::{capture_fingerprint, capture_identity};
use serde_json::{Value, json};

fn create(name: &str) -> FsOperation {
    FsOperation::Create {
        path: TreePath::from_components([name]),
        kind: EntryKind::File,
    }
}

#[derive(Clone, Copy)]
enum Interrupt {
    Cancel,
    Disconnect,
    Kill,
    #[cfg(windows)]
    KillOnProgress(usize),
    Replace(&'static str),
}

fn host(
    root: &Path,
    journal: &Path,
    ops: Vec<FsOperation>,
    interrupt: Option<(usize, Interrupt)>,
) -> Vec<Value> {
    let request = request(root, ops, &[], &[]);
    run_host(root, journal, request, interrupt)
}

fn request(root: &Path, ops: Vec<FsOperation>, overwrites: &[TreePath], entries: &[&str]) -> Value {
    let entries: Vec<_> = entries
        .iter()
        .map(|name| {
            let path = root.join(name);
            (
                TreePath::parse(name),
                json!({
                    "identity": capture_identity(&path).unwrap(),
                    "attributes": capture_fingerprint(&path).unwrap(),
                }),
            )
        })
        .collect();
    json!({
        "version": 2,
        "root": root,
        "approval": { "root_identity": capture_identity(root).unwrap(), "entries": entries },
        "plan": OperationPlan { ops },
        "overwrites": overwrites,
    })
}

fn run_host(
    root: &Path,
    journal: &Path,
    request: Value,
    interrupt: Option<(usize, Interrupt)>,
) -> Vec<Value> {
    run_host_command("--internal-save-host", root, journal, request, interrupt)
}

fn run_host_command(
    argument: &str,
    root: &Path,
    journal: &Path,
    request: Value,
    interrupt: Option<(usize, Interrupt)>,
) -> Vec<Value> {
    let exe = std::env::var_os("FYLER_TEST_APP_EXE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_fyler").into());
    let mut child = Command::new(exe)
        .arg(argument)
        .env("FYLER_UNDO_DIR", journal)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take();
    writeln!(input.as_mut().unwrap(), "{request}").unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let mut messages = Vec::new();
    #[cfg(windows)]
    let mut progress_count = 0;
    for line in output.lines() {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if let Some(progress) = message.get("Progress")
            && !progress["current"].is_null()
        {
            let index = progress["completed"].as_u64().unwrap() as usize;
            #[cfg(windows)]
            {
                progress_count += 1;
            }
            match interrupt {
                Some((boundary, Interrupt::Disconnect)) if boundary == index => drop(input.take()),
                Some((boundary, Interrupt::Cancel)) if boundary == index => {
                    input.as_mut().unwrap().write_all(b"C").unwrap();
                }
                Some((boundary, Interrupt::Kill)) if boundary == index => {
                    child.kill().unwrap();
                    drop(input.take());
                }
                #[cfg(windows)]
                Some((_, Interrupt::KillOnProgress(expected))) if progress_count == expected => {
                    child.kill().unwrap();
                    drop(input.take());
                }
                Some((boundary, Interrupt::Replace(path))) if boundary == index => {
                    let live = root.join(path);
                    fs::rename(live, root.join("parked")).unwrap();
                    fs::rename(root.join("replacement"), root.join(path)).unwrap();
                    input.as_mut().unwrap().write_all(b"R").unwrap();
                }
                _ => input.as_mut().unwrap().write_all(b"R").unwrap(),
            }
        }
        messages.push(message);
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    let killed = match interrupt {
        Some((_, Interrupt::Kill)) => true,
        #[cfg(windows)]
        Some((_, Interrupt::KillOnProgress(_))) => true,
        _ => false,
    };
    assert_eq!(
        output.status.success(),
        !killed,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    messages
}

#[test]
fn child_checks_approved_objects_after_requesting_permission_for_the_item() {
    for replace in [
        None,
        Some("folder/source"),
        Some("folder/target"),
        Some("folder"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let journal = temp.path().join("undo");
        fs::create_dir_all(root.join("folder")).unwrap();
        fs::write(root.join("folder/source"), b"original").unwrap();
        fs::write(root.join("folder/target"), b"existing").unwrap();
        if replace == Some("folder") {
            fs::create_dir(root.join("replacement")).unwrap();
            fs::hard_link(root.join("folder/source"), root.join("replacement/source")).unwrap();
            fs::hard_link(root.join("folder/target"), root.join("replacement/target")).unwrap();
        } else if let Some(path) = replace {
            let original = root.join(path);
            let replacement = root.join("replacement");
            fs::copy(&original, &replacement).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(replacement)
                .unwrap()
                .set_modified(fs::metadata(original).unwrap().modified().unwrap())
                .unwrap();
        }

        let target = TreePath::parse("folder/target");
        let request = request(
            &root,
            vec![
                create("before"),
                FsOperation::Move {
                    id: EntryId(1),
                    from: TreePath::parse("folder/source"),
                    to: target.clone(),
                },
                create("after"),
            ],
            &[target],
            &["folder", "folder/source", "folder/target"],
        );
        let messages = run_host(
            &root,
            &journal,
            request,
            replace.map(|path| (1, Interrupt::Replace(path))),
        );
        let finished = &messages.last().unwrap()["Finished"];
        let report: CommitReport = serde_json::from_value(finished["report"].clone()).unwrap();
        let transaction: UndoTransaction =
            serde_json::from_value(finished["transaction"].clone()).unwrap();
        assert_eq!(report.results[0].outcome, OpOutcome::Success);
        assert_eq!(report.results[2].outcome, OpOutcome::Success);
        if let Some(path) = replace {
            assert!(matches!(&report.results[1].outcome,
                OpOutcome::Skipped { reason } if reason.contains(&format!("Approved object changed: {path}"))
            ));
            assert_eq!(fs::read(root.join("folder/source")).unwrap(), b"original");
            assert_eq!(fs::read(root.join("folder/target")).unwrap(), b"existing");
            assert_eq!(transaction.steps.len(), 2);
        } else {
            assert_eq!(report.results[1].outcome, OpOutcome::Success);
            assert!(!root.join("folder/source").exists());
            assert_eq!(fs::read(root.join("folder/target")).unwrap(), b"original");
            assert_eq!(transaction.steps.len(), 4);
        }
    }
}

#[cfg(windows)]
#[test]
fn child_recycles_approved_files_and_directories_and_undo_restores_them() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let journal = temp.path().join("undo");
    fs::create_dir_all(root.join("folder")).unwrap();
    fs::write(root.join("delete.txt"), b"file content").unwrap();
    fs::write(root.join("folder/child.txt"), b"child content").unwrap();
    let plan = ["delete.txt", "folder"]
        .into_iter()
        .enumerate()
        .map(|(index, name)| FsOperation::Delete {
            id: EntryId(index as u64 + 1),
            path: TreePath::parse(name),
        })
        .collect();
    let request = request(&root, plan, &[], &["delete.txt", "folder"]);
    let messages = run_host(&root, &journal, request, None);
    let report: CommitReport =
        serde_json::from_value(messages.last().unwrap()["Finished"]["report"].clone())
            .unwrap_or_else(|error| panic!("{error}: {messages:?}"));
    assert!(report.all_succeeded(), "{report:?}");
    assert!(!root.join("delete.txt").exists());
    assert!(!root.join("folder").exists());
    let transaction: UndoTransaction =
        serde_json::from_value(messages.last().unwrap()["Finished"]["transaction"].clone())
            .unwrap();
    assert_eq!(transaction.steps.len(), 2);
    let log = fs::read_to_string(journal.join(&transaction.id).join("save-items.jsonl")).unwrap();
    for (index, (step, name)) in transaction
        .steps
        .iter()
        .zip(["delete.txt", "folder"])
        .enumerate()
    {
        let staging_directory = format!(".fyler-staged-{}-{index}", transaction.id);
        assert!(
            matches!(step, fyler_core::undo::UndoStep::RestoreDeleted { path, recycled_from: Some(staged), .. }
            if *path == root.join(name) && *staged == root.join(&staging_directory).join(name))
        );
        assert!(log.contains(&staging_directory));
        assert!(!root.join(staging_directory).exists());
    }
    let undo = fyler_fsops::apply_undo_cancellable(&transaction, &Default::default(), &mut |_| {});
    assert!(undo.all_succeeded(), "{undo:?}");
    assert_eq!(fs::read(root.join("delete.txt")).unwrap(), b"file content");
    assert_eq!(
        fs::read(root.join("folder/child.txt")).unwrap(),
        b"child content"
    );
}

#[test]
fn a_directory_created_by_the_plan_is_verified_from_its_receipt() {
    for replace in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let journal = temp.path().join("undo");
        fs::create_dir_all(root.join("replacement")).unwrap();
        let messages = host(
            &root,
            &journal,
            vec![
                FsOperation::Create {
                    path: TreePath::parse("folder"),
                    kind: EntryKind::Dir,
                },
                FsOperation::Create {
                    path: TreePath::parse("folder/child"),
                    kind: EntryKind::File,
                },
                create("after"),
            ],
            replace.then_some((1, Interrupt::Replace("folder"))),
        );
        let report: CommitReport =
            serde_json::from_value(messages.last().unwrap()["Finished"]["report"].clone()).unwrap();
        assert_eq!(report.results[0].outcome, OpOutcome::Success);
        if replace {
            assert!(matches!(&report.results[1].outcome,
                OpOutcome::Skipped { reason } if reason.contains("Approved object changed: folder")
            ));
        } else {
            assert_eq!(report.results[1].outcome, OpOutcome::Success);
        }
        assert_eq!(root.join("folder/child").is_file(), !replace);
        assert_eq!(report.results[2].outcome, OpOutcome::Success);
    }
}

#[test]
fn child_executes_multiple_operations_and_records_a_partial_result() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let journal = temp.path().join("undo");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("occupied"), b"existing content").unwrap();
    let ops = vec![create("first"), create("occupied"), create("third")];

    let messages = host(&root, &journal, ops.clone(), None);
    let finished = &messages.last().unwrap()["Finished"];
    let report: CommitReport = serde_json::from_value(finished["report"].clone()).unwrap();
    let transaction: UndoTransaction =
        serde_json::from_value(finished["transaction"].clone()).unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message.get("Progress").is_some())
    );
    assert_eq!(
        report
            .results
            .iter()
            .map(|result| &result.op)
            .collect::<Vec<_>>(),
        ops.iter().collect::<Vec<_>>()
    );
    assert_eq!(report.results[0].outcome, OpOutcome::Success);
    assert!(matches!(
        report.results[1].outcome,
        OpOutcome::Failed { progress: None, .. }
    ));
    assert_eq!(report.results[2].outcome, OpOutcome::Success);
    assert!(root.join("first").is_file());
    assert!(root.join("third").is_file());
    assert_eq!(
        fs::read(root.join("occupied")).unwrap(),
        b"existing content"
    );
    assert_eq!(transaction.steps.len(), 2);
    let manifest = fs::read_to_string(journal.join(&transaction.id).join("manifest.toml")).unwrap();
    let manifest = manifest.parse::<toml::Table>().unwrap();
    assert_eq!(manifest["state"].as_str(), Some("Preparing"));
    assert_eq!(manifest["steps"].as_array().unwrap().len(), 2);
}

#[test]
fn child_rejects_invalid_paths_and_unavailable_journals_before_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let journal = temp.path().join("undo");
    fs::create_dir(&root).unwrap();
    let escaping = FsOperation::Create {
        path: TreePath::from_components(["..", "outside"]),
        kind: EntryKind::File,
    };
    let request = host(&root, &journal, vec![create("first"), escaping], None);
    assert!(request[0].get("Rejected").is_some());
    assert!(!root.join("first").exists());
    assert!(!temp.path().join("outside").exists());

    fs::write(&journal, b"a file where the journal directory should be").unwrap();
    let request = host(
        &root,
        &journal,
        vec![create("first"), create("second")],
        None,
    );
    assert!(request[0].get("Rejected").is_some());
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn child_stops_at_the_next_operation_on_cancellation_or_lost_input() {
    for interrupt in [Interrupt::Cancel, Interrupt::Disconnect, Interrupt::Kill] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let journal = temp.path().join("undo");
        fs::create_dir(&root).unwrap();
        let messages = host(
            &root,
            &journal,
            vec![create("first"), create("second"), create("third")],
            Some((1, interrupt)),
        );
        if matches!(interrupt, Interrupt::Kill) {
            assert!(
                messages
                    .iter()
                    .all(|message| message.get("Finished").is_none())
            );
            let transaction_dir = fs::read_dir(&journal)
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| entry.file_type().unwrap().is_dir())
                .unwrap()
                .path();
            let records: Vec<Value> = fs::read_to_string(transaction_dir.join("save-items.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records.len(), 3);
            assert_eq!(
                records[0]["Plan"]["operations"].as_array().unwrap().len(),
                3
            );
            assert_eq!(records[1]["Started"]["index"], 0);
            assert_eq!(records[2]["Finished"]["index"], 0);
            assert_eq!(records[2]["Finished"]["outcome"], "Success");
            assert_eq!(
                records[2]["Finished"]["undo_steps"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        } else {
            let report: CommitReport =
                serde_json::from_value(messages.last().unwrap()["Finished"]["report"].clone())
                    .unwrap();
            assert_eq!(report.results[0].outcome, OpOutcome::Success);
            assert!(
                report.results[1..]
                    .iter()
                    .all(|result| matches!(result.outcome, OpOutcome::Skipped { .. }))
            );
        }
        assert!(root.join("first").exists());
        assert!(!root.join("second").exists());
        assert!(!root.join("third").exists());
        let retry = host(&root, &journal, vec![create("second")], None);
        assert!(retry[0].get("Rejected").is_some());
        assert!(!root.join("second").exists());
    }
}

#[cfg(windows)]
#[test]
fn media_copy_publishes_without_replacement_and_marks_interrupted_batch() {
    for existing_target in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        let targets = fixture.path().join("targets");
        let journal = fixture.path().join("journal");
        fs::create_dir(&targets).unwrap();
        fs::write(&source, b"approved data").unwrap();
        let target = targets.join("target");
        if existing_target {
            fs::write(&target, b"third-party data").unwrap();
        }
        let approval = json!({
            "source": capture_identity(&source).unwrap(),
            "source_parent": capture_identity(fixture.path()).unwrap(),
            "target_parent": capture_identity(&targets).unwrap(),
            "fingerprint": capture_fingerprint(&source).unwrap(),
        });
        let request = json!({
            "version": 1,
            "root": targets,
            "items": [
                { "from": source, "to": target, "approval": {"Ok": approval} },
                { "from": source, "to": targets.join("after"), "approval": {"Ok": approval} },
            ],
        });
        let messages = run_host_command(
            "--internal-media-copy-host",
            &targets,
            &journal,
            request.clone(),
            None,
        );
        let last = messages.last().unwrap();
        assert_eq!(fs::read(&source).unwrap(), b"approved data");
        let candidate = fs::read_dir(&journal)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();
        let media_log = fs::read_to_string(candidate.join("media-copy.jsonl")).unwrap();
        assert!(media_log.contains("Started"));
        assert!(media_log.contains("Finished"));
        if existing_target {
            assert!(last.get("TransferInterrupted").is_some(), "{last}");
            assert_eq!(fs::read(&target).unwrap(), b"third-party data");
            assert!(!targets.join("after").exists());
            assert_eq!(fs::read_dir(&targets).unwrap().count(), 2);
            let retry = run_host_command(
                "--internal-media-copy-host",
                &targets,
                &journal,
                request,
                None,
            );
            assert!(
                retry.last().unwrap()["Rejected"]
                    .as_str()
                    .unwrap()
                    .contains("recovery")
            );
        } else {
            assert!(last.get("Finished").is_some(), "{last}");
            assert_eq!(fs::read(&target).unwrap(), b"approved data");
            assert_eq!(fs::read(targets.join("after")).unwrap(), b"approved data");
            assert_eq!(fs::read_dir(&targets).unwrap().count(), 2);
        }
    }
}

#[cfg(windows)]
#[test]
fn media_move_replaces_only_approved_file_and_undo_restores_both() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("target");
    let source = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(&source, b"source data").unwrap();
    fs::write(root.join("item"), b"original target data").unwrap();
    let request = approved_media_move(&source, &root);
    let journal = fixture.path().join("journal");
    let lines = run_host_command("--internal-media-copy-host", &root, &journal, request, None);
    let last = &lines.last().unwrap()["Finished"];
    let report: CommitReport<usize> = serde_json::from_value(last["report"].clone()).unwrap();
    assert!(report.all_succeeded(), "{last}");
    let transaction: UndoTransaction = serde_json::from_value(last["transaction"].clone()).unwrap();
    assert_eq!(transaction.steps.len(), 1);
    assert!(!source.exists());
    assert_eq!(fs::read(root.join("item")).unwrap(), b"source data");
    assert_eq!(
        fyler_fsops::preflight_undo(&transaction),
        [fyler_core::undo::UndoStepStatus::Ready]
    );
    let undone = fyler_fsops::apply_undo_cancellable(
        &transaction,
        &std::sync::atomic::AtomicBool::new(false),
        &mut |_| {},
    );
    assert!(undone.all_succeeded(), "{undone:?}");
    assert_eq!(fs::read(&source).unwrap(), b"source data");
    assert_eq!(
        fs::read(root.join("item")).unwrap(),
        b"original target data"
    );
}

#[cfg(windows)]
#[test]
fn media_move_preserves_hidden_and_system_attributes_and_undo() {
    use std::os::windows::fs::MetadataExt;

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("target");
    let source = fixture.path().join("source");
    let target = root.join("item");
    fs::create_dir(&root).unwrap();
    fs::write(&source, b"source data").unwrap();
    fs::write(&target, b"original target data").unwrap();
    let attributes = Command::new("attrib.exe")
        .args(["+H", "+S"])
        .arg(&source)
        .output()
        .unwrap();
    assert!(attributes.status.success(), "{attributes:?}");
    let original = fs::metadata(&source).unwrap().file_attributes();
    assert_eq!(original & 0x6, 0x6);

    let lines = run_host_command(
        "--internal-media-copy-host",
        &root,
        &fixture.path().join("journal"),
        approved_media_move(&source, &root),
        None,
    );
    let last = &lines.last().unwrap()["Finished"];
    let report: CommitReport<usize> = serde_json::from_value(last["report"].clone()).unwrap();
    assert!(report.all_succeeded(), "{last}");
    assert_eq!(fs::metadata(&target).unwrap().file_attributes(), original);
    assert!(!source.exists());

    let transaction: UndoTransaction = serde_json::from_value(last["transaction"].clone()).unwrap();
    let result = fyler_fsops::apply_undo_cancellable(
        &transaction,
        &std::sync::atomic::AtomicBool::new(false),
        &mut |_| {},
    );
    assert!(result.all_succeeded(), "{result:?}");
    assert_eq!(fs::metadata(&source).unwrap().file_attributes(), original);
    assert_eq!(fs::read(&target).unwrap(), b"original target data");
}

#[cfg(windows)]
#[test]
fn media_move_rejects_readonly_source_before_staging_or_replacing() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("target");
    let source = fixture.path().join("source");
    let target = root.join("item");
    fs::create_dir(&root).unwrap();
    fs::write(&source, b"source data").unwrap();
    fs::write(&target, b"original target data").unwrap();
    let original = fs::metadata(&source).unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&source, readonly).unwrap();

    let lines = run_host_command(
        "--internal-media-copy-host",
        &root,
        &fixture.path().join("journal"),
        approved_media_move(&source, &root),
        None,
    );
    assert!(fs::metadata(&source).unwrap().permissions().readonly());
    fs::set_permissions(&source, original).unwrap();
    let last = &lines.last().unwrap()["Finished"];
    let report: CommitReport<usize> = serde_json::from_value(last["report"].clone()).unwrap();
    assert!(matches!(
        &report.results[0].outcome,
        OpOutcome::Skipped { reason } if reason.contains("cannot preserve")
    ));
    assert_eq!(fs::read(&source).unwrap(), b"source data");
    assert_eq!(fs::read(&target).unwrap(), b"original target data");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
}

#[cfg(windows)]
#[test]
fn media_move_owner_loss_preserves_approved_source_and_replacement() {
    for checkpoint in [3, 4] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("target");
        let source = fixture.path().join("source");
        fs::create_dir(&root).unwrap();
        fs::write(&source, b"source data").unwrap();
        fs::write(root.join("item"), b"original target data").unwrap();
        let request = approved_media_move(&source, &root);
        let journal = fixture.path().join("journal");
        run_host_command(
            "--internal-media-copy-host",
            &root,
            &journal,
            request.clone(),
            Some((0, Interrupt::KillOnProgress(checkpoint))),
        );
        assert_eq!(fs::read(&source).unwrap(), b"source data");
        let previous = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "previous"))
            .unwrap();
        assert_eq!(fs::read(previous).unwrap(), b"original target data");
        if checkpoint == 3 {
            assert!(!root.join("item").exists());
        } else {
            assert_eq!(fs::read(root.join("item")).unwrap(), b"source data");
        }
        let retry = run_host_command("--internal-media-copy-host", &root, &journal, request, None);
        assert!(
            retry.last().unwrap()["Rejected"]
                .as_str()
                .unwrap()
                .contains("recovery")
        );
    }
}

#[cfg(windows)]
fn approved_media_move(source: &Path, root: &Path) -> Value {
    let target = root.join("item");
    json!({
        "version": 1,
        "root": root,
        "items": [{
            "from": source,
            "to": target,
            "moving": true,
            "approval": {"Ok": {
                "source": capture_identity(source).unwrap(),
                "source_parent": capture_identity(source.parent().unwrap()).unwrap(),
                "target_parent": capture_identity(root).unwrap(),
                "fingerprint": capture_fingerprint(source).unwrap(),
                "previous": [capture_identity(&target).unwrap(), capture_fingerprint(&target).unwrap()],
            }}
        }]
    })
}

// AT-05/17. Real embedded Neovim and the product Host executable. Use only
// moves so this test doesn't require a Shell or touch the user's Recycle Bin.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires compatible Neovim"]
async fn vim_range_substitution_distinguishes_edits_from_approved_host_undo() -> anyhow::Result<()>
{
    use fyler_core::editor::{
        EditorCommand, EditorEngine, EditorEvent, EditorLine, Key, KeyInput, Modifiers,
    };
    use fyler_engine_nvim::{NvimConfig, NvimEngine};
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    const DEADLINE: Duration = Duration::from_secs(8);
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("tree");
    let journal = fixture.path().join("undo");
    fs::create_dir(&root)?;
    let names = ["old-a.txt", "old-b.txt", "old-hidden.bin"];
    for name in names {
        fs::write(root.join(name), name)?;
    }
    let identities = names.map(|name| capture_identity(&root.join(name)).unwrap());
    let check_tree = |expected: [&str; 3]| -> anyhow::Result<()> {
        assert_eq!(fs::read_dir(&root)?.count(), 3);
        for (i, name) in expected.iter().enumerate() {
            let path = root.join(name);
            assert_eq!(capture_identity(&path)?, identities[i]);
            assert_eq!(fs::read_to_string(path)?, names[i]);
        }
        Ok(())
    };

    let baseline =
        fyler_fsops::scan::scan_baseline(&root, &mut fyler_core::id::IdAllocator::new())?;
    let visible: Vec<_> = baseline
        .entries()
        .iter()
        .filter(|row| row.path.name().unwrap().ends_with(".txt"))
        .collect();
    let editable = visible.iter().map(|row| row.id).collect();
    let initial: Vec<_> = visible
        .iter()
        .map(|row| {
            EditorLine::new(format!(
                "{}{}",
                fyler_core::grammar::format_id_prefix(row.id),
                row.path.name().unwrap()
            ))
        })
        .collect();
    let renamed: Vec<_> = initial
        .iter()
        .map(|row| EditorLine::new(row.text.replace("old-", "new-")))
        .collect();
    let nvim = std::env::var_os("FYLER_NVIM_EXE").unwrap_or_else(|| "nvim".into());
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(nvim.into(), root.clone())).await?;
    let keys = |seq: &str| -> anyhow::Result<()> {
        for c in seq.chars() {
            let key = if c == '\n' { Key::Enter } else { Key::Char(c) };
            engine.send(EditorCommand::Key(KeyInput {
                key,
                mods: Modifiers::default(),
            }))?;
        }
        Ok(())
    };
    async fn wait_buffer(
        engine: &NvimEngine,
        expected: &[EditorLine],
        dirty: bool,
    ) -> anyhow::Result<()> {
        timeout(DEADLINE, async {
            loop {
                let snapshot = engine.snapshot();
                if snapshot.dirty == dirty && snapshot.lines.as_ref() == expected {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Expected {expected:?}, dirty={dirty}; got {:?}",
                engine.snapshot().lines
            )
        })?;
        Ok(())
    }
    engine.set_initial_lines(initial.clone())?;
    wait_buffer(&engine, &initial, false).await?;
    for attempt in 0..2 {
        keys("ggVj:s/old-/new-/\n")?;
        wait_buffer(&engine, &renamed, true).await?;
        check_tree(names)?;
        if attempt == 0 {
            keys("u")?;
            wait_buffer(&engine, &initial, false).await?;
            check_tree(names)?;
        }
    }
    keys(":w\n")?;
    let (tick, lines) = timeout(DEADLINE, async {
        loop {
            match events.recv().await.unwrap() {
                EditorEvent::CommitRequested { changedtick, lines } => break (changedtick, lines),
                EditorEvent::UndoRequested | EditorEvent::UndoStageRequested { .. } => {
                    panic!("dirty buffer u requested filesystem Undo")
                }
                _ => (),
            }
        }
    })
    .await?;
    assert!(engine.lock_for_commit(tick).await?);
    let plan = fyler_pipeline::projection::plan_visible_edit(
        &baseline,
        &lines,
        &Default::default(),
        &editable,
        &Default::default(),
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(plan.ops.len(), 2);
    for (i, name) in names[..2].iter().enumerate() {
        assert!(plan.ops.contains(&FsOperation::Move {
            id: visible[i].id,
            from: TreePath::parse(name),
            to: TreePath::parse(&name.replace("old-", "new-"))
        }));
    }
    check_tree(names)?;
    assert!(!journal.exists());

    // Approve exactly those two moves. No prebuilt transaction or mocked receipt.
    let approved = request(&root, plan.ops, &[], &names[..2]);
    let messages = run_host(&root, &journal, approved, None);
    let result = &messages.last().unwrap()["Finished"];
    let report: CommitReport = serde_json::from_value(result["report"].clone())?;
    assert!(report.all_succeeded(), "{report:?}");
    let transaction: UndoTransaction = serde_json::from_value(result["transaction"].clone())?;
    assert_eq!(transaction.steps.len(), 2);
    let after = ["new-a.txt", "new-b.txt", "old-hidden.bin"];
    check_tree(after)?;
    engine.send(EditorCommand::SetModifiable(true))?;
    engine.set_initial_lines(renamed.clone())?;
    wait_buffer(&engine, &renamed, false).await?;
    keys("u")?;
    timeout(DEADLINE, async {
        while !matches!(
            events.recv().await.unwrap(),
            EditorEvent::UndoStageRequested { .. }
        ) {}
    })
    .await?;
    check_tree(after)?;
    let undo = fyler_fsops::apply_undo_cancellable(&transaction, &Default::default(), &mut |_| {});
    assert!(undo.all_succeeded(), "{undo:?}");
    check_tree(names)
}
