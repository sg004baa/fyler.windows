//! Exercise the production executable's isolated worker, never a test decoder.
use std::{fs, path::Path, process::Command};

fn preview(path: &Path) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_fyler"))
        .args(["--internal-shell-dialog", "preview", "0", "0"])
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
    let mut xref = String::from("xref\n0 4\n0000000000 65535 f \n");
    for (index, object) in [
        "/Type /Catalog /Pages 2 0 R",
        "/Type /Pages /Kids [3 0 R] /Count 1",
        "/Type /Page /Parent 2 0 R /MediaBox [0 0 240 300] /Resources << >>",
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
        "{xref}trailer\n<< /Root 1 0 R /Size 4 >>\nstartxref\n{offset}\n%%EOF"
    )?;
    fs::write(&path, data)?;
    let out = preview(&path)?;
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
    assert!(matches!(
        doc.header,
        fyler_fsops::preview::Header::Bitmap { pages: 1, .. }
    ));
    Ok(())
}
