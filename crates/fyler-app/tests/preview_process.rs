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
    image::RgbaImage::from_pixel(4, 3, image::Rgba([32, 120, 200, 255])).save(&png)?;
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
