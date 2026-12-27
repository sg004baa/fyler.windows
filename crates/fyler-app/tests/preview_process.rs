//! Exercise the production executable's isolated worker, never a test decoder.
use std::{fs, path::Path, process::Command};

fn preview(path: &Path) -> std::io::Result<std::process::Output> {
    preview_page(path, "0")
}

fn preview_page(path: &Path, page: &str) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_fyler"))
        .args(["--internal-shell-dialog", "preview", page, "0"])
        .arg(path)
        .output()
}

#[test]
fn preview_worker_routes_text_and_fails_closed_after_replacement() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("UTF-8 日本語.txt");
    fs::write(&path, "Hello 🌸")?;
    let out = preview(&path)?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let response = std::str::from_utf8(&out.stdout)?;
    let (header, text) = response.split_once('\n').unwrap();
    assert_eq!(text, "Hello 🌸");
    assert!(matches!(
        serde_json::from_str::<fyler_fsops::preview::Header>(header)?,
        fyler_fsops::preview::Header::Text { partial: false, .. }
    ));
    fs::write(&path, b"\0\0")?;
    let out = preview(&path)?;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    fs::remove_file(&path)?;
    let out = preview(&path)?;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    Ok(())
}

#[test]
fn real_preview_worker_rejects_replacement_of_the_opened_root() -> anyhow::Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("root");
    fs::create_dir(&root)?;
    let path = root.join("example.txt");
    fs::write(&path, "Original")?;
    let expected = fyler_fsops::catalog::current_root_identity(&root).expect("opened root");
    let encoded = serde_json::to_string(&expected)?;
    let read = || {
        Command::new(env!("CARGO_BIN_EXE_fyler"))
            .args(["--internal-shell-dialog", "preview-rooted", "0", "0"])
            .arg(&path)
            .arg(&root)
            .arg(&encoded)
            .output()
    };
    let out = read()?;
    assert!(out.status.success());
    assert!(out.stdout.ends_with(b"Original"));
    fs::rename(&root, fixture.path().join("old-root"))?;
    fs::create_dir(&root)?;
    fs::write(&path, "Unrelated")?;
    let late = read()?;
    assert!(!late.status.success());
    assert!(late.stdout.is_empty());
    // The new root remains readable, it just does not satisfy this lease.
    assert!(preview(&path)?.stdout.ends_with(b"Unrelated"));
    Ok(())
}

#[test]
fn rooted_preview_revalidation_transfers_only_stamp_for_identical_authorized_bytes()
-> anyhow::Result<()> {
    use fyler_fsops::preview::{Document, Header, Stamp};
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("root");
    fs::create_dir(&root)?;
    let path = root.join("image.bmp");
    // A generated 24-bit BMP keeps the test independent of the GUI-only
    // image dependency on Linux. Each 120-pixel row is four-byte aligned.
    let write = |pixel: [u8; 4]| {
        const WIDTH: u32 = 120;
        const HEIGHT: u32 = 80;
        const PIXELS: u32 = WIDTH * HEIGHT * 3;
        let mut bytes = vec![0u8; 54];
        bytes[..2].copy_from_slice(b"BM");
        bytes[2..6].copy_from_slice(&(54 + PIXELS).to_le_bytes());
        bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&WIDTH.to_le_bytes());
        bytes[22..26].copy_from_slice(&HEIGHT.to_le_bytes());
        bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&24u16.to_le_bytes());
        bytes[34..38].copy_from_slice(&PIXELS.to_le_bytes());
        for _ in 0..WIDTH * HEIGHT {
            bytes.extend([pixel[2], pixel[1], pixel[0]]);
        }
        fs::write(&path, bytes)
    };
    write([32, 120, 200, 255])?;
    let expected = fyler_fsops::catalog::current_root_identity(&root).expect("opened root");
    let encoded = serde_json::to_string(&expected)?;
    let read = |previous: Option<Stamp>, rotation: &str| {
        Command::new(env!("CARGO_BIN_EXE_fyler"))
            .args([
                "--internal-shell-dialog",
                "preview-rooted-update",
                "0",
                rotation,
            ])
            .arg(&path)
            .arg(&root)
            .arg(&encoded)
            .arg(serde_json::to_string(&previous).unwrap())
            .output()
    };
    let split = |bytes: &[u8]| -> anyhow::Result<(Stamp, usize)> {
        let end = bytes.iter().position(|b| *b == b'\n').expect("stamp");
        Ok((serde_json::from_slice(&bytes[..end])?, end + 1))
    };
    let decode = |bytes: &[u8]| -> anyhow::Result<Document> {
        let end = bytes.iter().position(|b| *b == b'\n').expect("header");
        let doc = Document {
            header: serde_json::from_slice(&bytes[..end])?,
            data: bytes[end + 1..].to_owned(),
        };
        doc.validate()?;
        Ok(doc)
    };

    let full = read(None, "0")?;
    assert!(full.status.success());
    let (stamp, offset) = split(&full.stdout)?;
    let doc = decode(&full.stdout[offset..])?;
    assert!(matches!(
        doc.header,
        Header::Bitmap {
            width: 120,
            height: 80
        }
    ));
    assert_eq!(doc.data.len(), 120 * 80 * 4);
    let identical = read(Some(stamp), "0")?;
    assert!(identical.status.success());
    let (same, end) = split(&identical.stdout)?;
    assert_eq!(same, stamp);
    assert_eq!(identical.stdout.len(), end, "no redundant decoded pixels");

    let rotated = read(Some(stamp), "1")?;
    assert!(rotated.status.success());
    let (rotation_stamp, offset) = split(&rotated.stdout)?;
    assert_ne!(rotation_stamp, stamp);
    assert!(matches!(
        decode(&rotated.stdout[offset..])?.header,
        Header::Bitmap {
            width: 80,
            height: 120
        }
    ));

    // An in-place same-length rewrite that restores mtime must not reuse a
    // cached image.
    let old_mtime = fs::metadata(&path)?.modified()?;
    write([200, 120, 32, 255])?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(old_mtime)?;
    let changed = read(Some(stamp), "0")?;
    assert!(changed.status.success());
    let (changed_stamp, offset) = split(&changed.stdout)?;
    assert_ne!(changed_stamp, stamp);
    assert_ne!(decode(&changed.stdout[offset..])?.data, doc.data);

    fs::rename(&path, root.join("old-image.bmp"))?;
    write([200, 120, 32, 255])?;
    let replaced = read(Some(changed_stamp), "0")?;
    assert!(replaced.status.success());
    let (replacement_stamp, offset) = split(&replaced.stdout)?;
    assert_ne!(
        replacement_stamp, changed_stamp,
        "same bytes in another file are not a matching identity"
    );
    decode(&replaced.stdout[offset..])?;

    fs::rename(&root, fixture.path().join("old-root"))?;
    fs::create_dir(&root)?;
    write([200, 120, 32, 255])?;
    let rejected = read(Some(replacement_stamp), "0")?;
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    Ok(())
}

#[test]
fn rooted_preview_digest_detects_same_size_and_mtime_content_changes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("test.txt");
    fs::write(&path, b"first")?;
    let root = fyler_fsops::catalog::current_root_identity(dir.path()).expect("opened root");
    let read = |previous| {
        fyler_fsops::preview::read_in_root_update(dir.path(), &root, &path, 0, 0, previous)
    };
    let initial = read(None)?;
    assert_eq!(initial.document.unwrap().data, b"first");
    assert!(read(Some(initial.stamp))?.document.is_none());
    let mtime = fs::metadata(&path)?.modified()?;
    fs::write(&path, b"other")?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(mtime)?;
    assert_eq!(fs::metadata(&path)?.len(), 5);
    assert_eq!(fs::metadata(&path)?.modified()?, mtime);
    let changed = read(Some(initial.stamp))?;
    assert_ne!(changed.stamp, initial.stamp);
    assert_eq!(changed.document.unwrap().data, b"other");
    Ok(())
}

#[test]
fn preview_protocol_only_labels_supported_source_syntax() -> anyhow::Result<()> {
    use fyler_fsops::preview::{Header, Syntax};
    let root = tempfile::tempdir()?;
    for (name, syntax) in [
        ("probe.rs", Syntax::Code),
        ("probe.txt", Syntax::Plain),
        ("Dockerfile", Syntax::Script),
    ] {
        let file = root.path().join(name);
        fs::write(&file, "# comment 日本語")?;
        let output = preview(&file)?;
        assert!(output.status.success());
        let (head, text) = std::str::from_utf8(&output.stdout)?
            .split_once('\n')
            .unwrap();
        assert_eq!(text, "# comment 日本語");
        assert!(
            matches!(serde_json::from_str::<Header>(head)?,Header::Text{syntax:actual,..} if actual==syntax)
        );
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn marked_downloads_use_the_same_rooted_preview_and_keep_the_download_mark() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let text = root.join("marked.txt");
    let png = root.join("1794094384732.png_image.png");
    fs::write(&text, "test")?;
    // Generated 4x3 RGBA PNG; use the same valid fixture for GNU and
    // MSVC instead of relying on the MSVC-only UI image dependency.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x03, 0x08, 0x06, 0x00, 0x00, 0x00, 0xb4,
        0xf4, 0xae, 0xc6, 0x00, 0x00, 0x00, 0x12, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x50,
        0xa8, 0x38, 0xf1, 0x1f, 0x19, 0x33, 0x10, 0x14, 0x00, 0x00, 0xc4, 0x51, 0x1c, 0x75, 0x06,
        0x33, 0x1a, 0x39, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    fs::write(&png, PNG)?;
    let identity = fyler_fsops::catalog::current_root_identity(root).expect("opened root");
    let encoded = serde_json::to_string(&identity)?;
    let read = |path: &Path| {
        Command::new(env!("CARGO_BIN_EXE_fyler"))
            .args(["--internal-shell-dialog", "preview-rooted", "0", "0"])
            .arg(path)
            .arg(root)
            .arg(&encoded)
            .output()
    };
    let mark = b"[ZoneTransfer]\r\nZoneId=3\r\n";
    for path in [text, png] {
        let baseline = read(&path)?;
        assert!(
            baseline.status.success(),
            "{}",
            String::from_utf8_lossy(&baseline.stderr)
        );
        assert!(!baseline.stdout.is_empty());
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        fs::write(&stream, mark)?;

        let marked = read(&path)?;
        assert!(
            marked.status.success(),
            "{}",
            String::from_utf8_lossy(&marked.stderr)
        );
        assert_eq!(marked.stdout, baseline.stdout);
        assert_eq!(fs::read(&stream)?, mark);
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn generated_pdf_page_is_rendered_by_windows_data_pdf() -> anyhow::Result<()> {
    use std::fmt::Write;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("blank.pdf");
    let mut data = String::from("%PDF-1.4\n");
    let mut xref = String::from("xref\n0 6\n0000000000 65535 f \n");
    for (index, object) in [
        "/Type /Catalog /Pages 2 0 R",
        "/Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3",
        "/Type /Page /Parent 2 0 R /MediaBox [0 0 240 300] /Resources << >>",
        "/Type /Page /Parent 2 0 R /MediaBox [0 0 300 240] /Resources << >>",
        "/Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << >>",
    ]
    .iter()
    .enumerate()
    {
        writeln!(xref, "{:010} 00000 n ", data.len())?;
        writeln!(data, "{} 0 obj\n<< {} >>\nendobj", index + 1, object)?;
    }
    let offset = data.len();
    writeln!(
        data,
        "{xref}trailer\n<< /Root 1 0 R /Size 6 >>\nstartxref\n{offset}\n%%EOF"
    )?;
    fs::write(&path, data)?;
    for (page, expected) in [(0, 2), (1, 3), (2, 2)] {
        let out = preview_page(&path, &page.to_string())?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let split = out.stdout.iter().position(|b| *b == b'\n').unwrap();
        let doc = fyler_fsops::preview::Document {
            header: serde_json::from_slice(&out.stdout[..split])?,
            data: out.stdout[split + 1..].to_owned(),
        };
        doc.validate()?;
        let fyler_fsops::preview::Header::Pdf {
            page: index,
            pages: 3,
            sizes,
        } = doc.header
        else {
            anyhow::bail!("Not a page strip")
        };
        assert_eq!(index, page);
        assert_eq!(sizes.len(), expected);
        if page == 1 {
            assert!(sizes[0].0 < sizes[0].1 && sizes[1].0 > sizes[1].1 && sizes[2].0 == sizes[2].1);
        }
    }
    assert!(!preview_page(&path, "3")?.status.success());
    Ok(())
}

#[cfg(windows)]
#[test]
#[ignore = "requires a clean disposable Windows profile and an NTFS fixture"]
fn revoked_acl_hides_candidate_and_real_preview_while_control_remains_available()
-> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use fyler_core::tree::EntryKind;
    use fyler_fsops::catalog::{current_candidate_identity, current_root_identity};

    // Never accept an input path or alter a directory / owner ACL. Only this
    // generated file receives a narrowly scoped deny ACE for the test SID.
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("source");
    fs::create_dir(&root)?;
    let selected = root.join("selected.txt");
    let control = root.join("control.txt");
    fs::write(&selected, b"Original")?;
    fs::write(&control, b"Control")?;
    let identity = current_root_identity(&root).context("Cannot bind generated NTFS root")?;
    let expected = current_candidate_identity(&root, "selected.txt", EntryKind::File, false)
        .context("Cannot bind generated candidate")?;
    let encoded = serde_json::to_string(&identity)?;
    let rooted_preview = |path: &Path| {
        Command::new(env!("CARGO_BIN_EXE_fyler"))
            .args(["--internal-shell-dialog", "preview-rooted", "0", "0"])
            .arg(path)
            .arg(&root)
            .arg(&encoded)
            .output()
    };

    let script = fixture.path().join("file-acl.ps1");
    fs::write(
        &script,
        r#"
param(
    [Parameter(Mandatory)][string] $Target,
    [Parameter(Mandatory)][ValidateSet('deny','restore')][string] $Mode
)
$ErrorActionPreference = 'Stop'
if ((Split-Path -Leaf $Target) -cne 'selected.txt') { throw 'Not the generated fixture' }
$id = [Security.Principal.WindowsIdentity]::GetCurrent().User
$rights = [Security.AccessControl.FileSystemRights]::ReadData -bor [Security.AccessControl.FileSystemRights]::ReadAttributes -bor [Security.AccessControl.FileSystemRights]::ReadExtendedAttributes
$ace = [Security.AccessControl.FileSystemAccessRule]::new($id,$rights,[Security.AccessControl.AccessControlType]::Deny)
$acl = Get-Acl -LiteralPath $Target
if ($Mode -eq 'deny') { $acl.AddAccessRule($ace) }
else { $acl.RemoveAccessRuleSpecific($ace) }
Set-Acl -LiteralPath $Target -AclObject $acl
"#,
    )?;
    let set_access = |mode: &str| -> anyhow::Result<()> {
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&script)
            .arg("-Target")
            .arg(&selected)
            .args(["-Mode", mode])
            .output()?;
        ensure!(
            output.status.success(),
            "Generated ACL {mode} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };

    let before = rooted_preview(&selected)?;
    ensure!(before.status.success() && before.stdout.ends_with(b"Original"));
    let conditional = |previous: Option<fyler_fsops::preview::Stamp>| {
        Command::new(env!("CARGO_BIN_EXE_fyler"))
            .args(["--internal-shell-dialog", "preview-rooted-update", "0", "0"])
            .arg(&selected)
            .arg(&root)
            .arg(&encoded)
            .arg(serde_json::to_string(&previous).unwrap())
            .output()
    };
    let stamped = conditional(None)?;
    ensure!(stamped.status.success() && stamped.stdout.ends_with(b"Original"));
    let stamp_end = stamped
        .stdout
        .iter()
        .position(|b| *b == b'\n')
        .context("Missing stamp")?;
    let stamp = serde_json::from_slice(&stamped.stdout[..stamp_end])?;
    ensure!(conditional(Some(stamp))?.stdout.len() == stamp_end + 1);
    set_access("deny")?;
    let denied = (|| -> anyhow::Result<()> {
        ensure!(
            current_candidate_identity(&root, "selected.txt", EntryKind::File, false).is_none(),
            "Denied file metadata was advertised"
        );
        let out = rooted_preview(&selected)?;
        ensure!(
            !out.status.success() && out.stdout.is_empty(),
            "Denied bytes were published"
        );
        let refreshed = conditional(Some(stamp))?;
        ensure!(
            !refreshed.status.success() && refreshed.stdout.is_empty(),
            "Denied bytes or a conditional authorization were published"
        );
        ensure!(current_candidate_identity(&root, "control.txt", EntryKind::File, false).is_some());
        let other = rooted_preview(&control)?;
        ensure!(
            other.status.success() && other.stdout.ends_with(b"Control"),
            "Independent candidate unavailable"
        );
        Ok(())
    })();
    set_access("restore")?;
    denied?;
    assert_eq!(
        current_candidate_identity(&root, "selected.txt", EntryKind::File, false),
        Some(expected)
    );
    assert_eq!(fs::read(selected)?, b"Original");
    Ok(())
}

#[test]
fn warm_preview_protocol_is_one_shot_and_preserves_root_and_stamp_checks() -> anyhow::Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join(".zshrc.local");
    fs::write(&path, "# test\nexport FOO=1\n")?;
    let identity = fyler_fsops::catalog::current_root_identity(root).expect("root identity");
    let argv = Command::new(env!("CARGO_BIN_EXE_fyler"))
        .args(["--internal-shell-dialog", "preview-rooted-update", "0", "0"])
        .arg(&path)
        .arg(root)
        .arg(serde_json::to_string(&identity)?)
        .arg("null")
        .output()?;
    assert!(argv.status.success());
    let request = |previous| {
        serde_json::json!({
            "path": path, "root": root, "identity": identity,
            "page": 0, "rotation": 0, "previous": previous,
        })
    };
    let launch = || {
        Command::new(env!("CARGO_BIN_EXE_fyler"))
            .args(["--internal-shell-dialog", "preview-ready"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    };
    let send = |payload: serde_json::Value| -> anyhow::Result<std::process::Output> {
        let mut child = launch()?;
        child
            .stdin
            .take()
            .expect("request pipe")
            .write_all(&serde_json::to_vec(&payload)?)?;
        Ok(child.wait_with_output()?)
    };
    let warm = send(request(serde_json::Value::Null))?;
    assert!(warm.status.success());
    assert_eq!(warm.stdout, argv.stdout);
    let stamp = serde_json::from_slice(
        &warm.stdout[..warm.stdout.iter().position(|&b| b == b'\n').unwrap()],
    )?;
    let renewed = send(request(stamp))?;
    assert!(renewed.status.success());
    assert_eq!(renewed.stdout.iter().filter(|&&b| b == b'\n').count(), 1);

    let mut wrong = request(serde_json::Value::Null);
    wrong["identity"]["volume"] = serde_json::json!(identity.volume ^ 1);
    let denied = send(wrong)?;
    assert!(!denied.status.success());
    assert!(denied.stdout.is_empty());

    // Dropping the only request pipe without sending anything (parent exit
    // or aborted warm-up) leaves no decoder waiting indefinitely.
    let abandoned = launch()?.wait_with_output()?;
    assert!(!abandoned.status.success());
    assert!(abandoned.stdout.is_empty());
    Ok(())
}
