//! バッファ文字列に含めないツリーアイコン装飾。
//!
//! アイコンは常に組み込みNerd Fontグリフを使う。`config.font`の指定に
//! 左右されないよう、専用フォントファミリ([`font_family`])で描画する。

use std::path::Path;

use eframe::egui;
use fyler_core::grammar;

// PUA文字は編集ツールに欠落させられやすいため、エスケープ表記で固定する。
const DIRECTORY: &str = "\u{f413} ";
const DIRECTORY_OPEN: &str = "\u{eaf7} ";
const FILE: &str = "\u{ea7b} ";
const RUST: &str = "\u{e7a8} ";
const MARKDOWN: &str = "\u{e73e} ";
const TEXT: &str = "\u{f15c} ";
const TOML: &str = "\u{e6b2} ";

/// アイコン描画専用のフォントファミリ名。組み込みフォントだけを含み、
/// `config.font`に影響されずアイコンが同一に描画されることを保証する。
pub const FONT_FAMILY_NAME: &str = "fyler-icons";

/// アイコン描画専用のフォントファミリを返す。
pub fn font_family() -> egui::FontFamily {
    egui::FontFamily::Name(FONT_FAMILY_NAME.into())
}

/// 左ドック(ブックマーク・ドライブ)用のディレクトリアイコン。
pub fn directory() -> &'static str {
    DIRECTORY
}

/// conceal済みの表示名と展開状態に対応するNerd Fontアイコンを返す。
///
/// ディレクトリは展開状態でグリフを切り替える。拡張子判定は大文字小文字を
/// 区別しない。
pub fn for_display_name(display_name: &str, expanded: bool) -> &'static str {
    let (name, is_dir) = grammar::split_dir_suffix(display_name);
    if is_dir {
        return if expanded { DIRECTORY_OPEN } else { DIRECTORY };
    }

    match Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some(extension) if extension.eq_ignore_ascii_case("rs") => RUST,
        Some(extension) if extension.eq_ignore_ascii_case("md") => MARKDOWN,
        Some(extension) if extension.eq_ignore_ascii_case("txt") => TEXT,
        Some(extension) if extension.eq_ignore_ascii_case("toml") => TOML,
        _ => FILE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_directory_icon_from_grammar_suffix() {
        assert_eq!(for_display_name("  src/", false), DIRECTORY);
    }

    #[test]
    fn directory_icon_changes_by_expanded_state() {
        assert_eq!(for_display_name("src/", false), DIRECTORY);
        assert_eq!(for_display_name("src/", true), DIRECTORY_OPEN);
        // ファイルは展開状態に影響されない。
        assert_eq!(for_display_name("main.rs", true), RUST);
        assert_eq!(for_display_name("main.rs", false), RUST);
    }

    #[test]
    fn selects_icons_for_supported_extensions_case_insensitively() {
        assert_eq!(for_display_name("main.rs", false), RUST);
        assert_eq!(for_display_name("README.MD", false), MARKDOWN);
        assert_eq!(for_display_name("notes.TXT", false), TEXT);
        assert_eq!(for_display_name("Cargo.TOML", false), TOML);
    }

    #[test]
    fn selects_general_file_icon_for_other_files() {
        assert_eq!(for_display_name("archive.zip", false), FILE);
        assert_eq!(for_display_name("LICENSE", false), FILE);
    }
}

use std::collections::HashMap;
use std::time::{Duration, Instant};

use fyler_core::shell_menu::{SHELL_ICON_EDGE, ShellIcon};

const CACHE_AGE: Duration = Duration::from_secs(300);
const RETRY_AGE: Duration = Duration::from_secs(20);
const MAX_CACHED: usize = 128;
const MAX_REQUESTS: usize = 8;

#[derive(Clone)]
struct CachedIcon {
    texture: Option<egui::TextureHandle>,
    expires: Instant,
}

#[derive(Clone, Default)]
struct NativeIcons {
    entries: HashMap<ShellIcon, CachedIcon>,
    requests: Vec<ShellIcon>,
}

fn icons<T>(ctx: &egui::Context, callback: impl FnOnce(&mut NativeIcons) -> T) -> T {
    ctx.data_mut(|data| callback(data.get_temp_mut_or_default(egui::Id::new("fyler-native-icons"))))
}

pub(crate) fn native_texture(
    ctx: &egui::Context,
    display: &str,
    expanded: bool,
    entry: Option<(fyler_core::pane::PaneId, fyler_core::id::EntryId)>,
) -> Option<egui::TextureId> {
    let (name, is_dir) = grammar::split_dir_suffix(display);
    let key = if is_dir {
        ShellIcon::Folder { expanded }
    } else {
        let extension = Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .filter(|extension| {
                extension.len() <= 32
                    && extension
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_'))
            })
            .unwrap_or_default()
            .to_lowercase();
        match entry {
            Some((pane, entry)) if matches!(extension.as_str(), "exe" | "ico") => {
                ShellIcon::Individual {
                    pane: pane.get(),
                    changedtick: None,
                    entry,
                    extension,
                }
            }
            _ => ShellIcon::FileType(extension),
        }
    };
    let now = Instant::now();
    icons(ctx, |cache| {
        if let Some(entry) = cache.entries.get(&key).filter(|entry| entry.expires > now) {
            return entry.texture.as_ref().map(egui::TextureHandle::id);
        }
        cache.entries.retain(|_, entry| entry.expires > now);
        if cache.entries.len() < MAX_CACHED && cache.requests.len() < MAX_REQUESTS {
            cache.requests.push(key.clone());
            cache.entries.insert(
                key,
                CachedIcon {
                    texture: None,
                    expires: now + RETRY_AGE,
                },
            );
        }
        None
    })
}

pub(crate) fn take_requests(ctx: &egui::Context) -> Vec<ShellIcon> {
    if cfg!(windows) {
        icons(ctx, |cache| std::mem::take(&mut cache.requests))
    } else {
        Vec::new()
    }
}

pub(crate) fn receive(ctx: &egui::Context, key: ShellIcon, rgba: Option<&[u8]>) {
    let texture = rgba
        .filter(|rgba| rgba.len() == SHELL_ICON_EDGE.pow(2) * 4)
        .map(|rgba| {
            let image = egui::ColorImage::from_rgba_unmultiplied([SHELL_ICON_EDGE; 2], rgba);
            ctx.load_texture("Windows Shell icon", image, egui::TextureOptions::LINEAR)
        });
    let expires = Instant::now()
        + if texture.is_some() {
            CACHE_AGE
        } else {
            RETRY_AGE
        };
    icons(ctx, |cache| {
        if let Some(entry) = cache.entries.get_mut(&key) {
            *entry = CachedIcon { texture, expires };
        }
    });
}

pub(crate) fn draw_native(
    painter: &egui::Painter,
    rect: egui::Rect,
    texture: Option<egui::TextureId>,
    directory: bool,
    expanded: bool,
) {
    if let Some(texture) = texture {
        painter.image(
            texture,
            rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        return;
    }
    let rect = rect.shrink(2.0);
    let color = if directory {
        crate::theme::BLUE
    } else {
        crate::theme::TEXT_MUTED
    };
    if directory {
        let top = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * 0.55, 4.0));
        painter.rect_filled(top, 1.0, color);
        let body =
            egui::Rect::from_min_max(rect.left_top() + egui::vec2(0.0, 3.0), rect.right_bottom());
        if expanded {
            painter.rect_stroke(
                body,
                1.0,
                egui::Stroke::new(1.0, color),
                egui::StrokeKind::Inside,
            );
        } else {
            painter.rect_filled(body, 1.0, color);
        }
    } else {
        painter.rect_stroke(
            rect.shrink2(egui::vec2(1.5, 0.0)),
            1.0,
            egui::Stroke::new(1.0, color),
            egui::StrokeKind::Inside,
        );
    }
}
