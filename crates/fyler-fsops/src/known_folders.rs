//! Windows既知フォルダ(Known Folders)の実パス解決(issue #38「Downloadsの既定ソート」)。
//!
//! Explorerは`Downloads`既知フォルダを更新日時の降順で既定表示する。fyler-appは
//! ルートがこの既知フォルダかどうかを判定するために実パスを必要とするが、Win32 API
//! (`SHGetKnownFolderPath`)に触れてよいのは`fyler-fsops`だけ(AGENTS.md 絶対ルール3
//! 周辺の境界)なので、解決はこのモジュールに閉じ込める。

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// ユーザーの`Downloads`既知フォルダの実パスを返す。
///
/// Windowsでは`SHGetKnownFolderPath(FOLDERID_Downloads, ...)`で解決した実パスを返す。
/// 解決に失敗した場合は`None`(`USERPROFILE\Downloads`のような推測フォールバックはしない)。
///
/// 非Windowsでは常に`None`を返す。Windows既知フォルダは非Windowsには存在しないため、
/// これは代替経路ではなく「無い」ことの表明である。
///
/// 結果は[`LazyLock`]で1度だけ解決してキャッシュする(毎ナビゲーションでCOMを叩かない)。
pub fn downloads_dir() -> Option<&'static Path> {
    static CACHE: LazyLock<Option<PathBuf>> = LazyLock::new(resolve_downloads_dir);
    CACHE.as_deref()
}

#[cfg(windows)]
fn resolve_downloads_dir() -> Option<PathBuf> {
    use windows::Win32::UI::Shell::FOLDERID_Downloads;
    resolve_known_folder(&FOLDERID_Downloads)
}

#[cfg(windows)]
pub fn local_app_data() -> Option<PathBuf> {
    use windows::Win32::UI::Shell::FOLDERID_LocalAppData;
    resolve_known_folder(&FOLDERID_LocalAppData)
}

/// Exact OS/application installation paths for automatic filename indexing.
/// Do not guess by directory name or exclude data/settings folders such as
/// ProgramData and AppData. Explicitly enrolled roots can still be indexed.
#[cfg(windows)]
pub fn index_installation_dirs() -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::{
        FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_Windows, KF_FLAG_DONT_VERIFY,
    };
    let mut paths = [
        FOLDERID_Windows,
        FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX86,
    ]
    .iter()
    .filter_map(|id| resolve_known_folder_with(id, KF_FLAG_DONT_VERIFY))
    .filter(|path| path.is_absolute() && path.parent().is_some())
    .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
}

/// Exact regenerable per-user cache directories; use actual Known Folder
/// paths, not guessed profile names, TMP environment overrides, or AppData
/// broadly.
#[cfg(windows)]
pub fn index_profile_cache_dirs() -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_Profile, KF_FLAG_DONT_VERIFY};
    let folder = |id| {
        resolve_known_folder_with(id, KF_FLAG_DONT_VERIFY)
            .filter(|p| p.is_absolute() && p.parent().is_some())
    };
    let mut paths = Vec::new();
    if let Some(profile) = folder(&FOLDERID_Profile) {
        paths.extend(
            [
                ".rustup/toolchains",
                ".cargo/registry",
                ".cargo/git",
                ".cache",
            ]
            .map(|suffix| profile.join(suffix)),
        );
    }
    if let Some(local) = folder(&FOLDERID_LocalAppData) {
        paths.push(local.join("Temp"));
    }
    paths
}

#[cfg(windows)]
fn resolve_known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    resolve_known_folder_with(id, windows::Win32::UI::Shell::KF_FLAG_DEFAULT)
}

#[cfg(windows)]
fn resolve_known_folder_with(
    id: &windows::core::GUID,
    flags: windows::Win32::UI::Shell::KNOWN_FOLDER_FLAG,
) -> Option<PathBuf> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;

    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::SHGetKnownFolderPath;

    // SAFETY: `SHGetKnownFolderPath`はCoTaskMemで確保したNUL終端UTF-16文字列を`PWSTR`で返す。
    // `htoken = None`は現在のユーザーを意味する。
    let pwstr = unsafe { SHGetKnownFolderPath(id, flags, None) }.ok()?;
    if pwstr.0.is_null() {
        return None;
    }

    let mut len = 0usize;
    // SAFETY: Shell APIはNUL終端UTF-16文字列を返す。
    while unsafe { *pwstr.0.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len`は直前にNUL終端まで走査して得た範囲。
    let slice = unsafe { std::slice::from_raw_parts(pwstr.0, len) };
    let path = PathBuf::from(std::ffi::OsString::from_wide(slice));
    // SAFETY: `pwstr`はShell APIがCoTaskMemで返した文字列。解放漏れは不可。
    unsafe { CoTaskMemFree(Some(pwstr.0.cast::<c_void>())) };

    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

#[cfg(not(windows))]
fn resolve_downloads_dir() -> Option<PathBuf> {
    None
}

/// Resolve only the selected target. Do not reach out to a redirected folder,
/// launch WSL or touch a drive while merely drawing the sidebar.
#[cfg(all(windows, target_env = "msvc"))]
pub fn anchor_path(location: fyler_core::editor::AnchorLocation) -> Option<PathBuf> {
    use fyler_core::editor::AnchorLocation::*;
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures,
        FOLDERID_Profile, FOLDERID_SkyDrive, FOLDERID_Windows, KF_FLAG_DONT_VERIFY,
    };
    let folder = |id| resolve_known_folder_with(id, KF_FLAG_DONT_VERIFY);
    let path = match location {
        System => {
            let windows = folder(&FOLDERID_Windows)?;
            windows
                .ancestors()
                .take_while(|path| path.is_absolute())
                .last()?
                .to_path_buf()
        }
        Profile => folder(&FOLDERID_Profile)?,
        Desktop => folder(&FOLDERID_Desktop)?,
        Downloads => folder(&FOLDERID_Downloads)?,
        Documents => folder(&FOLDERID_Documents)?,
        Pictures => folder(&FOLDERID_Pictures)?,
        OneDrive => ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .find(|path| path.is_absolute())
            .or_else(|| folder(&FOLDERID_SkyDrive))?,
        Wsl => default_wsl_root()?,
        RecycleBin => return None,
    };
    path.is_absolute().then_some(path)
}

#[cfg(all(windows, target_env = "msvc"))]
fn default_wsl_root() -> Option<PathBuf> {
    const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
    fn string_value(key: &str, name: &str) -> Option<String> {
        let (kind, bytes) = crate::explorer_registry::read(key, name).ok()??;
        if kind != windows::Win32::System::Registry::REG_SZ.0 || !bytes.len().is_multiple_of(2) {
            return None;
        }
        let units = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect::<Vec<_>>();
        String::from_utf16(&units).ok()
    }
    let distribution = string_value(LXSS, "DefaultDistribution")?;
    // Parse the GUID before treating it as one registry-key segment.
    let id = distribution.strip_prefix('{')?.strip_suffix('}')?;
    if id.len() != 36
        || id.bytes().enumerate().any(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte != b'-'
            } else {
                !byte.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    let name = string_value(&format!(r"{LXSS}\{distribution}"), "DistributionName")?;
    // Never let a registry value insert another path component in the UNC root.
    if name.is_empty()
        || matches!(name.as_str(), "." | "..")
        || name
            .chars()
            .any(|ch| ch.is_control() || "\\/:*?\"<>|".contains(ch))
    {
        return None;
    }
    Some(PathBuf::from(format!("\\\\wsl.localhost\\{name}\\")))
}
