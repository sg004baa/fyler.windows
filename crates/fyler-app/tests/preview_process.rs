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
fn marked_download_is_not_previewed_even_when_decodable() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("mark.txt");
    fs::write(&path, "test")?;
    let mut ads = path.as_os_str().to_owned();
    ads.push(":Zone.Identifier");
    fs::write(ads, "[ZoneTransfer]\r\nZoneId=3\r\n")?;
    let out = preview(&path)?;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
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
