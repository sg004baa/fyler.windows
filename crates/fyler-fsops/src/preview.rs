//! Read-only, single-request Preview worker. Never registered as a shell
//! extension. Decoders consume bounded bytes, never paths, URIs or markup.
use crate::identity::capture_identity;
use anyhow::{Context, Result, ensure};
use fyler_core::{tree::EntryKind, undo::FileIdentity};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Cursor, Read},
    path::{Component, Path},
};

const TEXT: usize = 48 * 1024;
mod listing;
const MEDIA: usize = 16 * 1024 * 1024;
const EDGE: u32 = 1280;
// Three uncompressed page surfaces still fit in a single response envelope.
fn pdf_edge(page: u32, focus: u32, pages: u32) -> u32 {
    if pages == 1 {
        EDGE
    } else if page == focus {
        1024
    } else {
        512
    }
}
pub const MAX_RESPONSE: usize = (EDGE * EDGE * 4) as usize + 512 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
pub enum Syntax {
    #[default]
    Plain,
    Code,
    Script,
    Data,
    Config,
    Sql,
}
impl Syntax {
    fn for_path(path: &Path, ext: &str) -> Self {
        match ext {
            "rs" | "c" | "cpp" | "h" | "hpp" | "cs" | "js" | "ts" | "jsx" | "tsx" | "go"
            | "java" | "css" => Self::Code,
            "sh" | "ps1" | "py" | "rb" | "lua" | "vim" | "bat" => Self::Script,
            "json" => Self::Data,
            "ini" | "toml" | "yaml" | "yml" | "conf" | "env" | "gitignore" | "gitattributes"
            | "properties" => Self::Config,
            "sql" => Self::Sql,
            _ if path
                .file_name()
                .and_then(|p| p.to_str())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case("dockerfile")
                        || name.eq_ignore_ascii_case("makefile")
                        || matches!(
                            name.to_ascii_lowercase().as_str(),
                            ".zshrc" | ".zshenv" | ".zprofile" | ".bashrc" | ".bash_profile"
                        )
                        || name.starts_with(".zshrc.")
                        || name.starts_with(".bashrc.")
                }) =>
            {
                Self::Script
            }
            _ => Self::Plain,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub enum Header {
    Text {
        encoding: String,
        partial: bool,
        #[serde(default)]
        syntax: Syntax,
    },
    Bitmap {
        width: u32,
        height: u32,
    },
    Pdf {
        page: u32,
        pages: u32,
        sizes: Vec<(u32, u32)>,
    },
}

/// Digest of the exact bounded decoder input, file identity, path and view
/// parameters. It is not an ACL ticket: every conditional read still opens
/// the file and rechecks the path, identity and access before returning.
#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Stamp([u8; 32]);

pub struct Update {
    pub stamp: Stamp,
    /// None means that the newly read, authorized bytes and rendering
    /// parameters exactly match the supplied stamp.
    pub document: Option<Document>,
}

impl Stamp {
    fn new(
        path: &Path,
        id: &FileIdentity,
        page: u32,
        rotation: u8,
        partial: bool,
        bytes: &[u8],
        listing: bool,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(id.volume.to_le_bytes());
        digest.update(id.file.to_le_bytes());
        digest.update(page.to_le_bytes());
        digest.update([rotation, u8::from(partial), u8::from(listing)]);
        // Encoded OS bytes distinguish paths and syntax/decoder extension,
        // including native filenames not representable as UTF-8.
        let path = path.as_os_str().as_encoded_bytes();
        digest.update((path.len() as u64).to_le_bytes());
        digest.update(path);
        digest.update(bytes);
        Self(digest.finalize().into())
    }
}

pub struct Document {
    pub header: Header,
    /// UTF-8, or exactly width * height BGRA pixels per surface. Never compressed data.
    pub data: Vec<u8>,
}

impl Document {
    pub fn validate(&self) -> Result<()> {
        match self.header {
            Header::Pdf {
                page,
                pages,
                ref sizes,
            } => {
                let range = page_range(page, pages)?;
                ensure!(sizes.len() == range.len());
                let mut expected = 0;
                for (i, &(w, h)) in range.zip(sizes) {
                    let edge = pdf_edge(i, page, pages);
                    ensure!((1..=edge).contains(&w) && (1..=edge).contains(&h));
                    expected += (w * h * 4) as usize;
                }
                ensure!(self.data.len() == expected && expected < MAX_RESPONSE);
            }
            Header::Text { .. } => {
                ensure!(self.data.len() <= TEXT * 4);
                std::str::from_utf8(&self.data)?;
            }
            Header::Bitmap { width, height, .. } => {
                ensure!((1..=EDGE).contains(&width) && (1..=EDGE).contains(&height));
                ensure!(self.data.len() == (width * height * 4) as usize);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum ReadPurpose {
    PreviewBytes,
    #[cfg(windows)]
    ShellIcon,
}

// Attribute probes run parent first. Never follow a junction into a cloud
// placeholder. A failed/ambiguous probe is not permission to try a data read.
fn check_path(path: &Path, _purpose: ReadPurpose) -> Result<()> {
    ensure!(
        path.is_absolute()
            && path
                .components()
                .all(|c| !matches!(c, Component::ParentDir | Component::CurDir))
    );
    #[cfg(windows)]
    {
        use std::path::Prefix;
        ensure!(
            matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        );
        ensure!(
            path.components()
                .all(|c| !matches!(c,Component::Normal(s) if s.to_string_lossy().contains(':')))
        );
    }
    for item in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        #[cfg(windows)]
        {
            use crate::onedrive::{
                FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
                FILE_ATTRIBUTE_RECALL_ON_OPEN,
            };
            use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            let reject = FILE_ATTRIBUTE_REPARSE_POINT.0
                | FILE_ATTRIBUTE_OFFLINE
                | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
                | FILE_ATTRIBUTE_RECALL_ON_OPEN;
            ensure!(crate::winattr::get(item)? & reject == 0);
        }
        #[cfg(not(windows))]
        ensure!(!fs::symlink_metadata(item)?.is_symlink());
    }
    #[cfg(windows)]
    if matches!(_purpose, ReadPurpose::ShellIcon) {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        // Do not hand marked paths to the Shell for individual icons.
        // A denied stream probe also fails closed for that route.
        // Preview itself only supplies bounded bytes to its supported decoders
        // and neither reads nor removes the Windows download marker.
        let mut zone = crate::long_path::to_fs(path).into_os_string();
        zone.push(":Zone.Identifier");
        ensure!(
            matches!(fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_NO_RECALL.0|FILE_FLAG_OPEN_REPARSE_POINT.0).open(zone),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
        );
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn open_for_shell_icon(path: &Path) -> Result<fs::File> {
    Ok(open_checked(path, ReadPurpose::ShellIcon)?.file)
}

struct CheckedFile {
    file: fs::File,
    id: FileIdentity,
    metadata: fs::Metadata,
}

fn open_checked(path: &Path, purpose: ReadPurpose) -> Result<CheckedFile> {
    check_path(path, purpose)?;
    ensure!(fs::symlink_metadata(crate::long_path::to_fs(path))?.is_file());
    open_file_after_probe(path, purpose)
}

fn open_file_after_probe(path: &Path, purpose: ReadPurpose) -> Result<CheckedFile> {
    let physical = crate::long_path::to_fs(path);
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_NO_RECALL.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .share_mode(FILE_SHARE_READ.0);
    }
    let file = options.open(physical)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file());
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(metadata.file_attributes() & 0x0044_1400 == 0);
    }
    check_path(path, purpose)?;
    let id = read_identity(&file, path)?;
    ensure!(id == capture_identity(path)?);
    Ok(CheckedFile { file, id, metadata })
}

fn read_identity(file: &fs::File, _path: &Path) -> Result<FileIdentity> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        crate::identity::capture_handle_identity(HANDLE(file.as_raw_handle()))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok(FileIdentity {
            volume: meta.dev(),
            file: u128::from(meta.ino()),
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = file;
        capture_identity(_path)
    }
}

pub fn read(path: &Path, page: u32, rotation: u8) -> Result<Document> {
    read_matching(path, page, rotation, None)
}

/// Preview only inside the exact directory opened by the owning pane.
pub fn read_in_root(
    root: &Path,
    expected_root: &FileIdentity,
    path: &Path,
    page: u32,
    rotation: u8,
) -> Result<Document> {
    ensure!(
        path != root && path.starts_with(root),
        "Preview is outside the approved folder"
    );
    let matches = || crate::catalog::current_root_identity(root).as_ref() == Some(expected_root);
    ensure!(matches(), "Preview folder no longer matches the pane");
    let doc = read(path, page, rotation)?;
    ensure!(matches(), "Preview folder changed while reading");
    Ok(doc)
}

/// Re-read and authorize the ordinary popup's bounded input. A matching
/// cryptographic stamp skips decoding/allocation, not access verification.
pub fn read_in_root_update(
    root: &Path,
    expected_root: &FileIdentity,
    path: &Path,
    page: u32,
    rotation: u8,
    previous: Option<Stamp>,
) -> Result<Update> {
    ensure!(
        path != root && path.starts_with(root),
        "Preview is outside the approved folder"
    );
    let matches = || crate::catalog::current_root_identity(root).as_ref() == Some(expected_root);
    ensure!(matches(), "Preview folder no longer matches the pane");
    let (stamp, document) = read_matching_inner(
        path,
        page,
        rotation,
        None,
        DecodeMode::Conditional(previous),
    )?;
    ensure!(matches(), "Preview folder changed while reading");
    Ok(Update {
        stamp: stamp.context("Missing preview stamp")?,
        document,
    })
}

/// An index hit is a read-only ticket, not an arbitrary path to decode.
#[derive(Serialize, Deserialize)]
pub struct IndexedSource {
    pub scope: std::path::PathBuf,
    pub scope_id: FileIdentity,
    pub relative: String,
    pub file_id: FileIdentity,
    pub kind: EntryKind,
}
impl IndexedSource {
    fn verified(&self) -> Result<std::path::PathBuf> {
        ensure!(
            crate::index_io::safe_relative(&self.relative),
            "Invalid indexed preview path"
        );
        ensure!(
            crate::catalog::current_root_identity(&self.scope).as_ref() == Some(&self.scope_id),
            "Indexed preview scope changed"
        );
        let (id, attrs) =
            crate::catalog::current_candidate(&self.scope, &self.relative, self.kind, true)
                .context("Indexed preview path unavailable")?;
        ensure!(
            id == self.file_id && !attrs.is_placeholder,
            "Indexed preview object changed or is offline"
        );
        Ok(self
            .relative
            .split('/')
            .fold(self.scope.clone(), |base, c| base.join(c)))
    }
}
/// Run in the same isolated Preview Host as ordinary rich previews. Check
/// list permissions and both identities before and after any decoder work.
pub fn read_indexed(source: &IndexedSource, page: u32, rotation: u8) -> Result<Document> {
    let path = source.verified()?;
    let doc = read_matching(&path, page, rotation, Some(&source.file_id))?;
    ensure!(
        source.verified()? == path,
        "Indexed preview proof changed during decode"
    );
    Ok(doc)
}

// A caller with the captured identity of one selected object (e.g. a
// Recycle Bin item) can refuse replacement before reading any of its bytes.
pub fn read_matching(
    path: &Path,
    page: u32,
    rotation: u8,
    expected: Option<&FileIdentity>,
) -> Result<Document> {
    read_matching_inner(path, page, rotation, expected, DecodeMode::Always)?
        .1
        .context("Missing preview content")
}

enum DecodeMode {
    Always,
    Conditional(Option<Stamp>),
}

fn read_matching_inner(
    path: &Path,
    page: u32,
    rotation: u8,
    expected: Option<&FileIdentity>,
    mode: DecodeMode,
) -> Result<(Option<Stamp>, Option<Document>)> {
    // Probe the ancestors before inspecting the type. A directory preview
    // is a freshly authorized listing, never a cached or recursive tree.
    check_path(path, ReadPurpose::PreviewBytes)?;
    let kind = fs::symlink_metadata(crate::long_path::to_fs(path))?;
    if kind.is_dir() {
        let (id, doc) = listing::directory(path, expected)?;
        return stamped_listing(path, &id, page, rotation, mode, doc);
    }
    ensure!(kind.is_file());
    let CheckedFile {
        mut file,
        id,
        metadata: meta,
    } = open_file_after_probe(path, ReadPurpose::PreviewBytes)?;
    ensure!(
        expected.is_none_or(|expected| *expected == id),
        "Preview source was replaced"
    );
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    // A bounded prefix supports text even when the name has an arbitrary
    // suffix, e.g. .zshrc.local. Keep executable file names away from
    // the decoder route; preview never executes an input.
    ensure!(!matches!(
        ext.as_str(),
        "exe" | "dll" | "com" | "msi" | "sys" | "scr"
    ));
    if ext == "zip" {
        // Inspect central-directory metadata only, not compressed payloads.
        let doc = listing::archive(&mut file, meta.len())?;
        verify_file_after_read(path, &id, &meta)?;
        return stamped_listing(path, &id, page, rotation, mode, doc);
    }
    let mut bytes = Vec::with_capacity(meta.len().min((TEXT + 1) as u64) as usize);
    (&file).take((TEXT + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        let doc = listing::archive(&mut file, meta.len())?;
        verify_file_after_read(path, &id, &meta)?;
        return stamped_listing(path, &id, page, rotation, mode, doc);
    }
    let is_pdf = bytes.starts_with(b"%PDF-");
    let system_image = matches!(
        ext.as_str(),
        "avif"
            | "heif"
            | "heic"
            | "dng"
            | "nef"
            | "arw"
            | "cr2"
            | "cr3"
            | "orf"
            | "raf"
            | "rw2"
            | "raw"
    );
    // Do not dispatch an arbitrary format to an installed system codec.
    // The supported native-image suffixes retain the existing explicit route.
    let raster_format = image::guess_format(&bytes).ok().is_some_and(|format| {
        matches!(
            format,
            image::ImageFormat::Png
                | image::ImageFormat::Jpeg
                | image::ImageFormat::Gif
                | image::ImageFormat::WebP
                | image::ImageFormat::Bmp
                | image::ImageFormat::Ico
                | image::ImageFormat::Tiff
        )
    });
    let media = is_pdf || system_image || raster_format;
    if media {
        ensure!(meta.len() <= MEDIA as u64, "Preview media is too large");
        bytes.reserve((meta.len() as usize).saturating_sub(bytes.len()));
        (&file)
            .take((MEDIA + 1 - bytes.len()) as u64)
            .read_to_end(&mut bytes)?;
    }
    let limit = if media { MEDIA } else { TEXT };
    let partial = bytes.len() > limit;
    bytes.truncate(limit);
    ensure!(!media || !partial);
    // Hash the bounded bytes, not mtime/size. These attributes cannot prove
    // equality after an in-place or same-length rewrite. Preserve the
    // partial flag and page/rotation so only the exact prior view can reuse
    // its rendered content.
    let (stamp, unchanged) = match mode {
        DecodeMode::Always => (None, false),
        DecodeMode::Conditional(previous) => {
            let stamp = Stamp::new(path, &id, page, rotation, partial, &bytes, false);
            (Some(stamp), previous == Some(stamp))
        }
    };
    let doc = if unchanged {
        None
    } else {
        let doc = if media {
            if is_pdf {
                pdf(&bytes, page)?
            } else if system_image {
                native_image(&bytes, rotation)?
            } else {
                raster(&bytes, rotation)?
            }
        } else {
            // Existing recognized text formats retain strict CP932 on
            // Windows. An unknown suffix is accepted only if the prefix
            // is strict Unicode text (UTF-8 or an explicit UTF-16 BOM).
            let allow_legacy = matches!(
                ext.as_str(),
                "" | "txt"
                    | "md"
                    | "log"
                    | "csv"
                    | "tsv"
                    | "json"
                    | "xml"
                    | "toml"
                    | "ini"
                    | "conf"
                    | "yaml"
                    | "yml"
                    | "rs"
                    | "c"
                    | "cpp"
                    | "h"
                    | "hpp"
                    | "cs"
                    | "js"
                    | "ts"
                    | "tsx"
                    | "jsx"
                    | "go"
                    | "html"
                    | "css"
                    | "sql"
                    | "lua"
                    | "java"
                    | "py"
                    | "rb"
                    | "sh"
                    | "ps1"
                    | "bat"
                    | "vim"
                    | "gitignore"
                    | "gitattributes"
                    | "lock"
                    | "env"
                    | "properties"
            );
            let mut doc = text(bytes, partial, allow_legacy)?;
            if let Header::Text { syntax, .. } = &mut doc.header {
                *syntax = Syntax::for_path(path, &ext);
            }
            doc
        };
        doc.validate()?;
        Some(doc)
    };
    // Re-open after decoding: an ACL revocation during rendering must hide
    // the result even when an old handle can still read it.
    verify_file_after_read(path, &id, &meta)?;
    Ok((stamp, doc))
}

fn verify_file_after_read(path: &Path, id: &FileIdentity, prior: &fs::Metadata) -> Result<()> {
    let again = open_checked(path, ReadPurpose::PreviewBytes)?;
    ensure!(
        &again.id == id
            && again.metadata.len() == prior.len()
            && again.metadata.modified()? == prior.modified()?
    );
    Ok(())
}

// For lists, the newly enumerated visible names (including their kind suffix
// and partial flag) are the exact rendering input. No old listing is treated
// as an authorization ticket or reused without this new read.
fn stamped_listing(
    path: &Path,
    id: &FileIdentity,
    page: u32,
    rotation: u8,
    mode: DecodeMode,
    doc: Document,
) -> Result<(Option<Stamp>, Option<Document>)> {
    doc.validate()?;
    match mode {
        DecodeMode::Always => Ok((None, Some(doc))),
        DecodeMode::Conditional(previous) => {
            let partial = matches!(doc.header, Header::Text { partial: true, .. });
            let stamp = Stamp::new(path, id, page, rotation, partial, &doc.data, true);
            Ok((Some(stamp), (previous != Some(stamp)).then_some(doc)))
        }
    }
}

fn text(mut bytes: Vec<u8>, partial: bool, _allow_legacy: bool) -> Result<Document> {
    let (encoding, body) = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let le = bytes[0] == 0xff;
        ensure!(bytes.len().is_multiple_of(2) || partial);
        let mut units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| {
                if le {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            })
            .collect();
        if partial && units.last().is_some_and(|u| (0xd800..=0xdbff).contains(u)) {
            units.pop();
        }
        (
            if le { "UTF-16LE" } else { "UTF-16BE" },
            String::from_utf16(&units)?,
        )
    } else {
        let bom = bytes.starts_with(&[0xef, 0xbb, 0xbf]);
        if bom {
            bytes.drain(..3);
        }
        match String::from_utf8(bytes) {
            Ok(s) => ("UTF-8", s),
            Err(error) if partial && error.utf8_error().error_len().is_none() => {
                let valid_up_to = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                bytes.truncate(valid_up_to);
                ("UTF-8", String::from_utf8(bytes)?)
            }
            #[cfg(windows)]
            Err(error) if !bom && _allow_legacy => {
                use windows::Win32::Globalization::{
                    IsDBCSLeadByteEx, MB_ERR_INVALID_CHARS, MultiByteToWideChar,
                };
                let bytes = error.as_bytes();
                let mut out = vec![0u16; bytes.len()];
                // SAFETY: both slices are bounded by TEXT; the binding derives their lengths.
                let mut n = unsafe {
                    MultiByteToWideChar(932, MB_ERR_INVALID_CHARS, bytes, Some(&mut out))
                };
                if n == 0
                    && partial
                    && let Some((&lead, complete)) = bytes.split_last()
                    && unsafe { IsDBCSLeadByteEx(932, lead) }.is_ok()
                {
                    // Only a trailing incomplete lead byte may be omitted.
                    // Conversion of the remaining prefix must still be strict.
                    n = unsafe {
                        MultiByteToWideChar(932, MB_ERR_INVALID_CHARS, complete, Some(&mut out))
                    };
                }
                ensure!(n > 0);
                ("CP932", String::from_utf16(&out[..n as usize])?)
            }
            Err(error) => return Err(error.into()),
        }
    };
    ensure!(
        !body
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    );
    Ok(Document {
        header: Header::Text {
            encoding: encoding.into(),
            partial,
            syntax: Syntax::Plain,
        },
        data: body.into_bytes(),
    })
}

fn raster(bytes: &[u8], rotation: u8) -> Result<Document> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(96 * 1024 * 1024);
    use image::ImageDecoder;
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    // Retain ImageReader::decode's pre-allocation check when reading EXIF.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = decoder.orientation()?;
    let img = image::DynamicImage::from_decoder(decoder)?;
    let mut img = if img.width().max(img.height()) > EDGE {
        img.thumbnail(EDGE, EDGE)
    } else {
        img
    };
    img.apply_orientation(orientation);
    let img = match rotation % 4 {
        1 => img.rotate90(),
        2 => img.rotate180(),
        3 => img.rotate270(),
        _ => img,
    };
    let (width, height) = (img.width(), img.height());
    let mut data = img.into_rgba8().into_raw();
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(Document {
        header: Header::Bitmap { width, height },
        data,
    })
}

fn page_range(index: u32, pages: u32) -> Result<std::ops::Range<u32>> {
    ensure!(index < pages, "Page outside document");
    Ok(index.saturating_sub(1)..index.saturating_add(2).min(pages))
}

#[cfg(not(windows))]
fn pdf(_: &[u8], _: u32) -> Result<Document> {
    anyhow::bail!("requires Windows.Data.Pdf")
}

#[cfg(not(windows))]
fn native_image(_: &[u8], _: u8) -> Result<Document> {
    anyhow::bail!("requires an installed Windows image codec")
}

/// Use only already-checked bytes. Keep the apartment until all native
/// objects have been dropped, including on an error from an optional codec.
#[cfg(windows)]
fn with_stream(
    bytes: &[u8],
    decode: impl FnOnce(&windows::Storage::Streams::InMemoryRandomAccessStream) -> Result<Document>,
) -> Result<Document> {
    use windows::{
        Storage::Streams::{DataWriter, InMemoryRandomAccessStream},
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { RoUninitialize() };
        }
    }
    // One isolated CLI worker owns this apartment for the lifetime of the call.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
    let _apt = Apartment;
    let input = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::new()?;
    writer.WriteBytes(bytes)?;
    ensure!(input.WriteAsync(&writer.DetachBuffer()?)?.join()? as usize == bytes.len());
    input.Seek(0)?;
    decode(&input)
}

#[cfg(any(test, windows))]
fn scaled_axes(width: u32, height: u32) -> Result<(u32, u32)> {
    ensure!((1..=16384).contains(&width) && (1..=16384).contains(&height));
    let edge = width.max(height).max(EDGE);
    Ok(((width * EDGE / edge).max(1), (height * EDGE / edge).max(1)))
}

#[cfg(windows)]
fn native_image(bytes: &[u8], rotation: u8) -> Result<Document> {
    use windows::{
        Graphics::Imaging::{
            BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapRotation, BitmapTransform,
            ColorManagementMode, ExifOrientationMode,
        },
        Storage::Streams::{Buffer, DataReader},
    };
    with_stream(bytes, |input| {
        // Frame zero only. No codec installation or fallback to an external app.
        let decoder = BitmapDecoder::CreateAsync(input)?.join()?;
        let (w, h) = scaled_axes(decoder.PixelWidth()?, decoder.PixelHeight()?)?;
        let transform = BitmapTransform::new()?;
        transform.SetScaledWidth(w)?;
        transform.SetScaledHeight(h)?;
        transform.SetRotation(match rotation % 4 {
            1 => BitmapRotation::Clockwise90Degrees,
            2 => BitmapRotation::Clockwise180Degrees,
            3 => BitmapRotation::Clockwise270Degrees,
            _ => BitmapRotation::None,
        })?;
        let bitmap = decoder
            .GetSoftwareBitmapTransformedAsync(
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Straight,
                &transform,
                ExifOrientationMode::RespectExifOrientation,
                ColorManagementMode::DoNotColorManage,
            )?
            .join()?;
        // EXIF and user rotation may swap the axes. Trust neither the requested
        // size nor source metadata to describe the actual output allocation.
        let width = u32::try_from(bitmap.PixelWidth()?)?;
        let height = u32::try_from(bitmap.PixelHeight()?)?;
        ensure!((1..=EDGE).contains(&width) && (1..=EDGE).contains(&height));
        let size = width * height * 4;
        let buffer = Buffer::Create(size)?;
        bitmap.CopyToBuffer(&buffer)?;
        ensure!(buffer.Length()? == size);
        let mut data = vec![0; size as usize];
        DataReader::FromBuffer(&buffer)?.ReadBytes(&mut data)?;
        Ok(Document {
            header: Header::Bitmap { width, height },
            data,
        })
    })
}

#[cfg(windows)]
fn pdf(bytes: &[u8], index: u32) -> Result<Document> {
    with_stream(bytes, |input| render_pages(input, index))
}

#[cfg(windows)]
fn render_pages(
    input: &windows::Storage::Streams::InMemoryRandomAccessStream,
    index: u32,
) -> Result<Document> {
    use windows::{
        Data::Pdf::{PdfDocument, PdfPageRenderOptions},
        Storage::Streams::{Buffer, DataReader, InMemoryRandomAccessStream, InputStreamOptions},
    };
    let doc = PdfDocument::LoadFromStreamAsync(input)?.join()?;
    let pages = doc.PageCount()?;
    ensure!(!doc.IsPasswordProtected()? && index < pages);
    let mut sizes = Vec::with_capacity(3);
    let mut pixels = Vec::new();
    // Load the file once and decode only the requested page and its
    // immediate neighbours. One identity and access recheck covers all.
    for i in page_range(index, pages)? {
        let page = doc.GetPage(i)?;
        let size = page.Size()?;
        ensure!(
            size.Width.is_finite()
                && size.Height.is_finite()
                && size.Width > 0.
                && size.Height > 0.
        );
        let edge = pdf_edge(i, index, pages);
        let scale = edge as f32 / size.Width.max(size.Height);
        let opts = PdfPageRenderOptions::new()?;
        opts.SetDestinationWidth(((size.Width * scale) as u32).clamp(1, edge))?;
        opts.SetDestinationHeight(((size.Height * scale) as u32).clamp(1, edge))?;
        let output = InMemoryRandomAccessStream::new()?;
        page.RenderWithOptionsToStreamAsync(&output, &opts)?
            .join()?;
        page.Close()?;
        let len = u32::try_from(output.Size()?)?;
        ensure!(len > 0 && len <= MEDIA as u32);
        output.Seek(0)?;
        let buffer = output
            .ReadAsync(&Buffer::Create(len)?, len, InputStreamOptions::None)?
            .join()?;
        ensure!(buffer.Length()? == len);
        let mut data = vec![0u8; len as usize];
        DataReader::FromBuffer(&buffer)?.ReadBytes(&mut data)?;
        let surface = raster(&data, 0)?;
        let Header::Bitmap { width, height, .. } = surface.header else {
            anyhow::bail!("Invalid page")
        };
        ensure!(width <= edge && height <= edge);
        sizes.push((width, height));
        pixels.extend_from_slice(&surface.data);
    }
    Ok(Document {
        header: Header::Pdf {
            page: index,
            pages,
            sizes,
        },
        data: pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn indexed_native_pdf_selected_page_uses_generated_file_only() -> Result<()> {
        use std::io::Write as _;
        let fixture = tempfile::tempdir()?;
        let file = fixture.path().join("generated.pdf");
        let mut data = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 48 48] /Resources << >> >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 48 48] /Resources << >> >>",
        ];
        for (index, object) in objects.iter().enumerate() {
            offsets.push(data.len());
            writeln!(data, "{} 0 obj\n{object}\nendobj", index + 1)?;
        }
        let offset = data.len();
        writeln!(data, "xref\n0 5\n0000000000 65535 f ")?;
        for entry in offsets {
            writeln!(data, "{entry:010} 00000 n ")?;
        }
        writeln!(
            data,
            "trailer\n<< /Root 1 0 R /Size 5 >>\nstartxref\n{offset}\n%%EOF"
        )?;
        fs::write(&file, data)?;
        let proof = IndexedSource {
            scope: fixture.path().to_owned(),
            scope_id: crate::catalog::current_root_identity(fixture.path()).unwrap(),
            relative: "generated.pdf".into(),
            file_id: capture_identity(&file)?,
            kind: EntryKind::File,
        };
        assert!(read_indexed(&proof, 2, 0).is_err());
        let result = read_indexed(&proof, 1, 0)?;
        assert!(matches!(
            result.header,
            Header::Pdf {
                page: 1,
                pages: 2,
                ..
            }
        ));
        result.validate()
    }

    #[cfg(windows)]
    #[test]
    fn marking_a_file_still_blocks_individual_shell_icon_reads() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("sample.ico");
        fs::write(&path, b"fixture")?;
        assert!(open_for_shell_icon(&path).is_ok());
        let mut stream = path.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        fs::write(&stream, "[ZoneTransfer]\r\nZoneId=3\r\n")?;
        assert!(open_for_shell_icon(&path).is_err());
        assert!(open_checked(&path, ReadPurpose::PreviewBytes).is_ok());
        Ok(())
    }

    #[test]
    fn indexed_raster_is_bounded_and_never_decodes_replaced_files() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("generated.png");
        image::RgbaImage::from_pixel(4, 3, image::Rgba([32, 120, 200, 255])).save(&path)?;
        let source = IndexedSource {
            scope: fixture.path().to_owned(),
            scope_id: crate::catalog::current_root_identity(fixture.path()).unwrap(),
            relative: "generated.png".into(),
            file_id: capture_identity(&path)?,
            kind: EntryKind::File,
        };
        let doc = read_indexed(&source, 1, 0)?;
        assert!(matches!(
            doc.header,
            Header::Bitmap {
                width: 4,
                height: 3
            }
        ));
        doc.validate()?;
        fs::rename(&path, fixture.path().join("original.png"))?;
        image::RgbaImage::from_pixel(1, 2, image::Rgba([0, 0, 0, 255])).save(&path)?;
        assert!(read_indexed(&source, 1, 0).is_err());
        Ok(())
    }

    #[test]
    fn approved_preview_refuses_a_different_open_handle_at_the_same_path() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("file.txt");
        let old = tmp.path().join("old.txt");
        fs::write(&path, "Original")?;
        let expected = capture_identity(&path)?;
        assert_eq!(
            read_matching(&path, 0, 0, Some(&expected))?.data,
            b"Original"
        );
        fs::rename(&path, &old)?;
        fs::write(&path, "Replaced")?;
        assert_eq!(read(&path, 0, 0)?.data, b"Replaced");
        assert!(read_matching(&path, 0, 0, Some(&expected)).is_err());
        Ok(())
    }

    #[test]
    fn bounded_text_handles_bom_and_split_characters_but_not_binary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.txt");
        fs::write(&path, [0xfe, 0xff, 0x65, 0xe5])?;
        assert_eq!(read(&path, 0, 0)?.data, "日".as_bytes());
        let mut big = "x".repeat(TEXT - 1);
        big.push('🌸');
        fs::write(&path, big)?;
        let doc = read(&path, 0, 0)?;
        assert_eq!(doc.data.len(), TEXT - 1);
        assert!(matches!(doc.header, Header::Text { partial: true, .. }));
        fs::write(&path, b"a\0b")?;
        assert!(read(&path, 0, 0).is_err());
        Ok(())
    }

    #[test]
    fn unrecognized_suffix_is_strict_unicode_text_with_filename_syntax() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(".zshrc.local");
        fs::write(&path, "# custom 日本語\nexport FOO=1\n")?;
        let doc = read(&path, 0, 0)?;
        assert_eq!(doc.data, "# custom 日本語\nexport FOO=1\n".as_bytes());
        assert!(matches!(
            doc.header,
            Header::Text {
                syntax: Syntax::Script,
                partial: false,
                ..
            }
        ));
        fs::write(&path, b"abc\0def")?;
        assert!(read(&path, 0, 0).is_err());
        // A byte sequence acceptable in a legacy codepage is not sufficient
        // to turn an unknown binary suffix into readable text.
        fs::write(&path, [0x93, 0xfa, 0x96, 0x7b])?;
        assert!(read(&path, 0, 0).is_err());
        fs::write(&path, [0xff, 0xfe, 0x61, 0x00])?;
        assert_eq!(read(&path, 0, 0)?.data, b"a");
        Ok(())
    }

    #[test]
    fn directory_preview_lists_only_direct_children_and_renews_verified_names() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("folder");
        fs::create_dir(&folder)?;
        fs::create_dir(folder.join("nested"))?;
        fs::write(
            folder.join("nested").join("must-not-appear.txt"),
            b"hidden descendant",
        )?;
        fs::write(folder.join("hello.txt"), b"content is not read")?;
        let root_id = crate::catalog::current_root_identity(root.path()).unwrap();
        let first = read_in_root_update(root.path(), &root_id, &folder, 0, 0, None)?;
        assert_eq!(first.document.unwrap().data, b"nested/\nhello.txt\n");
        let again = read_in_root_update(root.path(), &root_id, &folder, 0, 0, Some(first.stamp))?;
        assert!(again.document.is_none());

        let identity = capture_identity(&folder)?;
        fs::write(folder.join("new.txt"), b"")?;
        let changed = read_in_root_update(root.path(), &root_id, &folder, 0, 0, Some(again.stamp))?;
        assert!(changed.document.is_some());
        let source = IndexedSource {
            scope: root.path().to_owned(),
            scope_id: root_id,
            relative: "folder".into(),
            file_id: identity.clone(),
            kind: EntryKind::Dir,
        };
        assert!(read_indexed(&source, 0, 0)?.data.ends_with(b"new.txt\n"));

        fs::rename(&folder, root.path().join("old"))?;
        fs::create_dir(&folder)?;
        assert!(read_matching(&folder, 0, 0, Some(&identity)).is_err());
        assert!(read_indexed(&source, 0, 0).is_err());
        assert_eq!(read(&folder, 0, 0)?.data, b"Empty directory");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_preview_never_follows_a_child_or_selected_symlink() -> Result<()> {
        let root = tempfile::tempdir()?;
        let selected = root.path().join("selected");
        let target = root.path().join("target");
        fs::create_dir(&selected)?;
        fs::create_dir(&target)?;
        fs::write(target.join("private-child"), b"")?;
        let link = selected.join("link");
        std::os::unix::fs::symlink(&target, &link)?;
        let doc = read(&selected, 0, 0)?;
        assert_eq!(doc.data, b"link\n");
        assert!(read(&link, 0, 0).is_err());
        Ok(())
    }

    #[test]
    fn bounded_zip_preview_does_not_extract_or_read_members() -> Result<()> {
        use std::io::Write;
        let root = tempfile::tempdir()?;
        let path = root.path().join("ordinary.zip");
        let file = fs::File::create(&path)?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("nested/child.txt", options)?;
        // This archive exceeds the previous MEDIA cap. Only the central
        // directory and bounded EOCD search are read.
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..17 {
            zip.write_all(&chunk)?;
        }
        zip.start_file("nested/other.txt", options)?;
        zip.write_all(b"never decoded")?;
        zip.add_directory("empty/", options)?;
        zip.start_file("top.txt", options)?;
        zip.write_all(b"never shown")?;
        zip.finish()?;
        let doc = read(&path, 0, 0)?;
        assert_eq!(doc.data, b"empty/\nnested/\ntop.txt\n");
        assert!(!root.path().join("nested").exists());
        assert!(!root.path().join("top.txt").exists());
        let root_id = crate::catalog::current_root_identity(root.path()).unwrap();
        let first = read_in_root_update(root.path(), &root_id, &path, 0, 0, None)?;
        let next = read_in_root_update(root.path(), &root_id, &path, 0, 0, Some(first.stamp))?;
        assert!(next.document.is_none());
        Ok(())
    }

    #[test]
    fn a_utf8_bom_should_not_reinterpret_invalid_payload_as_cp932() {
        assert!(text(vec![0xef, 0xbb, 0xbf, 0x93, 0xfa], false, true).is_err());
    }
    #[test]
    fn partial_utf8_with_bom_discards_only_a_split_trailing_character() -> Result<()> {
        let doc = text([0xef, 0xbb, 0xbf, b'x', 0xf0, 0x9f].to_vec(), true, true)?;
        assert_eq!(doc.data, b"x");
        assert!(matches!(
            doc.header,
            Header::Text {
                encoding,
                partial: true,
                ..
            } if encoding == "UTF-8"
        ));
        assert!(text([0xef, 0xbb, 0xbf, b'x', 0xff, b'y'].to_vec(), true, true).is_err());
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn cp932_partial_preview_accepts_only_the_trailing_split_lead_byte() -> Result<()> {
        let bytes = [0x93, 0xfa, 0x96, 0x7b, 0x82]; // 日本 + split lead byte
        let doc = text(bytes.to_vec(), true, true)?;
        assert_eq!(std::str::from_utf8(&doc.data)?, "日本");
        assert!(matches!(doc.header,Header::Text{partial:true,encoding,..} if encoding=="CP932"));
        assert!(text(bytes.to_vec(), false, true).is_err());
        Ok(())
    }

    #[test]
    fn pdf_strip_is_bounded_and_rejects_partial_or_extra_pages() -> Result<()> {
        assert_eq!(page_range(0, 1)?, 0..1);
        assert_eq!(pdf_edge(0, 0, 1), EDGE);
        let bytes: usize = (0..3).map(|i| 4 * pdf_edge(i, 1, 3).pow(2) as usize).sum();
        assert!(bytes + 256 < MAX_RESPONSE);
        assert_eq!(page_range(0, 5000)?, 0..2);
        assert_eq!(page_range(4500, 5000)?, 4499..4502);
        assert_eq!(page_range(4999, 5000)?, 4998..5000);
        assert_eq!(page_range(u32::MAX - 1, u32::MAX)?, u32::MAX - 2..u32::MAX);
        assert!(page_range(4, 4).is_err());
        let make = |sizes| Document {
            header: Header::Pdf {
                page: 1,
                pages: 8,
                sizes,
            },
            data: vec![0; 12],
        };
        make(vec![(1, 1); 3]).validate()?;
        assert!(make(vec![(1, 1); 2]).validate().is_err());
        assert!(make(vec![(1, 1); 4]).validate().is_err());
        assert!(make(vec![(u32::MAX, 1); 3]).validate().is_err());
        assert!(make(vec![(2, 1); 3]).validate().is_err());
        Ok(())
    }

    #[test]
    fn rejected_input_never_reaches_a_viewer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("no.exe");
        fs::write(&path, "# not executable")?;
        assert!(read(&path, 0, 0).is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(read(&link, 0, 0).is_err());
        }
        let bad = Document {
            header: Header::Bitmap {
                width: u32::MAX,
                height: 1024,
            },
            data: vec![],
        };
        assert!(bad.validate().is_err());
        Ok(())
    }

    #[test]
    fn native_image_dimensions_never_upscale_or_wrap() -> Result<()> {
        assert_eq!(scaled_axes(32, 16)?, (32, 16));
        assert_eq!(scaled_axes(4000, 6000)?, (853, EDGE));
        assert_eq!(scaled_axes(16384, 1)?, (EDGE, 1));
        assert!(scaled_axes(0, 1).is_err());
        assert!(scaled_axes(4, u32::MAX).is_err());
        Ok(())
    }

    #[test]
    fn jpeg_exif_is_applied_before_user_rotation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("orientation.jpg");
        image::RgbImage::new(8, 4).save(&path)?;
        let mut bytes = fs::read(&path)?;
        // APP1 with one little-endian TIFF orientation tag (6 = clockwise).
        bytes.splice(2..2,b"\xff\xe1\x00\x22Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".iter().copied());
        fs::write(&path, &bytes)?;
        assert_eq!(
            read(&path, 0, 0)?.header,
            Header::Bitmap {
                width: 4,
                height: 8
            }
        );
        assert_eq!(
            read(&path, 0, 1)?.header,
            Header::Bitmap {
                width: 8,
                height: 4
            }
        );
        assert_eq!(fs::read(&path)?, bytes);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn installed_codec_uses_bounded_stream_and_rotates_first_frame() -> Result<()> {
        // Exercise the Windows decoder with a system PNG codec; HEIF/RAW
        // availability must be recorded separately per test machine.
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2560, 1280, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png)?;
        let doc = native_image(bytes.get_ref(), 1)?;
        doc.validate()?;
        assert_eq!(
            doc.header,
            Header::Bitmap {
                width: 640,
                height: 1280
            }
        );
        assert_eq!(&doc.data[..4], &[3, 2, 1, 255]);
        assert!(native_image(b"not an image", 0).is_err());
        Ok(())
    }

    #[test]
    fn first_frame_is_bounded_rotated_and_converted_to_bgra() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("image.png");
        image::RgbaImage::from_pixel(8, 4, image::Rgba([1, 2, 3, 255])).save(&path)?;
        let doc = read(&path, 0, 1)?;
        assert_eq!(
            doc.header,
            Header::Bitmap {
                width: 4,
                height: 8,
            }
        );
        assert_eq!(&doc.data[..4], &[3, 2, 1, 255]);
        Ok(())
    }
}
