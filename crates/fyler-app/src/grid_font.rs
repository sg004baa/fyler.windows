//! DirectWrite registration is process-local. Keep the same face and cell
//! advance for the painted grid, IME box, gutter and Neovim resize messages.
use anyhow::{Context, Result, ensure};
use std::{fs, io::Read, path::Path};

fn family(data: &[u8]) -> Result<String> {
    let face = ttf_parser::Face::parse(data, 0).context("Invalid font")?;
    face.names()
        .into_iter()
        .filter(|name| name.name_id == ttf_parser::name_id::FAMILY)
        .filter_map(|name| Some((name.language_id != 0x409, name.to_string()?)))
        .filter(|(_, name)| !name.is_empty() && !name.chars().any(char::is_control))
        .min_by_key(|(other, _)| *other)
        .map(|(_, name)| name)
        .context("No font family")
}

fn read(path: &Path) -> Result<Vec<u8>> {
    const MAX: u64 = 32 * 1024 * 1024;
    ensure!(path.is_absolute(), "Use an absolute font path");
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX,
        "Not a supported font file"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Reparse, offline or recall-on-access placeholders.
        ensure!(
            metadata.file_attributes() & (0x400 | 0x1000 | 0x40000 | 0x400000) == 0,
            "Choose a local font file"
        );
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX, "Font file too large");
    Ok(bytes)
}

#[cfg(all(windows, target_env = "msvc"))]
pub(crate) use direct::{Fonts, GridFont};
#[cfg(all(windows, target_env = "msvc"))]
mod direct {
    use super::*;
    use gpui::{SharedString, TextSystem, px};
    use std::{borrow::Cow, collections::BTreeMap, path::PathBuf};

    #[derive(Default)]
    pub(crate) struct Fonts(BTreeMap<Option<PathBuf>, GridFont>);

    #[derive(Clone)]
    pub(crate) struct GridFont {
        pub family: SharedString,
        pub cell_width: f32,
        pub warning: bool,
    }

    impl Fonts {
        fn load(&mut self, path: Option<&Path>, text: &TextSystem) -> Result<GridFont> {
            let key = path.map(Path::to_owned);
            if let Some(loaded) = self.0.get(&key) {
                return Ok(loaded.clone());
            }
            let bytes = match path {
                Some(path) => {
                    ensure!(self.0.len() < 5, "Restart to free cached fonts");
                    Cow::Owned(read(path)?)
                }
                None => Cow::Borrowed(fyler_gui::app::BUILTIN_FONT_BYTES),
            };
            let family: SharedString = family(bytes.as_ref())?.into();
            text.add_fonts(vec![bytes])?;
            let font = text.resolve_font(&gpui::font(family.clone()));
            let width = text
                .advance(font, px(15.), '0')
                .ok()
                .map(|v| f32::from(v.width))
                .filter(|n| (4.0..=24.0).contains(n))
                .unwrap_or(9.);
            let choice = GridFont {
                family,
                cell_width: width,
                warning: false,
            };
            self.0.insert(key, choice.clone());
            Ok(choice)
        }

        pub fn select(&mut self, path: Option<&Path>, text: &TextSystem) -> GridFont {
            let mut fallback = self.load(None, text).unwrap_or_else(|_| GridFont {
                family: "Consolas".into(),
                cell_width: 9.,
                warning: true,
            });
            if let Some(path) = path {
                match self.load(Some(path), text) {
                    Ok(chosen) => return chosen,
                    Err(error) => {
                        eprintln!("Could not load configured grid font: {error:#}");
                        fallback.warning = true;
                    }
                }
            }
            fallback
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grid_font_reads_family_not_filename_and_rejects_invalid_or_large_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("different-name.ttf");
        fs::write(&path, fyler_gui::app::BUILTIN_FONT_BYTES)?;
        assert!(
            family(&read(&path)?)?
                .to_lowercase()
                .contains("moralerspace")
        );
        fs::write(&path, b"not-a-font")?;
        assert!(family(&read(&path)?).is_err());
        fs::File::create(&path)?.set_len(33 * 1024 * 1024)?;
        assert!(read(&path).is_err());
        assert!(read(Path::new("relative.ttf")).is_err());
        Ok(())
    }
}
