//! User-level, explicit workspace snapshots. One ordered atomic catalog;
//! names never become paths. Named snapshots never contain window geometry,
//! dirty text, Undo, checkpoints or credentials.
use super::{SessionState, atomic_write, encode, parse, validate};
use anyhow::{Context, Result, bail, ensure};
use std::{fs, path::Path};

const MAX_CATALOG: u64 = 8 * 1024 * 1024;
const LIMIT: usize = 128;
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 80
        && !name.chars().any(char::is_control)
        && !name.contains(" -> ")
}

#[derive(Default)]
pub struct Catalog(Vec<(String, SessionState)>);
impl Catalog {
    pub fn list(&self) -> Vec<String> {
        self.0.iter().map(|(s, _)| s.clone()).collect()
    }
    fn locate(&self, name: &str) -> Result<usize> {
        self.0
            .iter()
            .position(|(key, _)| key.to_lowercase() == name.to_lowercase())
            .context("No workspace by that name")
    }
    pub fn get(&self, name: &str) -> Result<SessionState> {
        Ok(self.0[self.locate(name)?].1.clone())
    }
    fn fresh(&self, name: &str) -> Result<()> {
        ensure!(
            valid_name(name),
            "Use a non-empty name of at most 80 characters"
        );
        ensure!(
            self.locate(name).is_err(),
            "Already saved; use :FylerWorkspace! save NAME to update"
        );
        Ok(())
    }
    fn add(&mut self, name: &str, mut state: SessionState) -> Result<()> {
        self.fresh(name)?;
        ensure!(self.0.len() < LIMIT, "Workspace list full");
        state.window = None;
        validate(&state)?;
        self.0.push((name.into(), state));
        Ok(())
    }
    pub fn edit(
        &mut self,
        verb: &str,
        name: &str,
        confirmed: bool,
        state: Option<SessionState>,
    ) -> Result<()> {
        match verb {
            "save" => {
                let mut snapshot = state.context("Missing workspace snapshot")?;
                snapshot.window = None;
                validate(&snapshot)?;
                if confirmed && let Ok(index) = self.locate(name) {
                    self.0[index].1 = snapshot;
                } else {
                    self.add(name, snapshot)?;
                }
            }
            "rename" | "copy" => {
                let (from, to) = name.split_once(" -> ").context("Use OLD -> NEW")?;
                let i = self.locate(from)?;
                self.fresh(to)?;
                if verb == "rename" {
                    self.0[i].0 = to.to_owned();
                } else {
                    self.add(to, self.0[i].1.clone())?;
                }
            }
            "up" | "down" => {
                let i = self.locate(name)?;
                let j = if verb == "up" {
                    i.saturating_sub(1)
                } else {
                    (i + 1).min(self.0.len() - 1)
                };
                self.0.swap(i, j);
            }
            "delete" => {
                ensure!(
                    confirmed,
                    "Use :FylerWorkspace! delete NAME to remove only the saved layout"
                );
                let i = self.locate(name)?;
                self.0.remove(i);
            }
            _ => bail!("Use list, save, open, add, window, copy, rename, up, down or delete"),
        }
        Ok(())
    }

    fn load(path: &Path) -> Result<Self> {
        let bytes = match fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
            Ok(m) => {
                ensure!(m.len() <= MAX_CATALOG, "Workspace list too large");
                fs::read_to_string(path)?
            }
        };
        let table = bytes.parse::<toml::Table>()?;
        ensure!(
            table.get("version").and_then(|v| v.as_integer()) == Some(1),
            "Unsupported workspace catalog"
        );
        let rows = table
            .get("entries")
            .and_then(|v| v.as_array())
            .context("Missing workspace list")?;
        let mut result = Self::default();
        for row in rows {
            let name = row
                .get("name")
                .and_then(|s| s.as_str())
                .context("Missing workspace name")?;
            let data = row
                .get("session")
                .and_then(|v| v.as_table())
                .context("Missing saved panes")?;
            let state = parse(&data.to_string())?;
            ensure!(
                data.get("panes")
                    .and_then(|p| p.as_array())
                    .is_some_and(|p| p.len() == state.panes.len()),
                "Workspace layout would be truncated"
            );
            result.add(name, state)?;
        }
        Ok(result)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let mut table = toml::Table::new();
        table.insert("version".into(), 1.into());
        let values = self
            .0
            .iter()
            .map(|(name, state)| -> Result<_> {
                let mut row = toml::Table::new();
                row.insert("name".into(), toml::Value::String(name.clone()));
                row.insert("session".into(), toml::Value::Table(encode(state)?));
                Ok(toml::Value::Table(row))
            })
            .collect::<Result<Vec<_>>>()?;
        table.insert("entries".into(), toml::Value::Array(values));
        let contents = table.to_string();
        ensure!(
            contents.len() as u64 <= MAX_CATALOG,
            "Workspace list too large"
        );
        atomic_write(path, &contents)
    }
}

pub fn with_catalog<T>(
    dir: &Path,
    write: bool,
    run: impl FnOnce(&mut Catalog) -> Result<T>,
) -> Result<T> {
    fs::create_dir_all(dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("workspaces.lock"))?;
    lock.try_lock().context("Workspace list is busy; retry")?;
    let result = (|| {
        let file = dir.join("workspaces.toml");
        let mut catalog = Catalog::load(&file)?;
        let result = run(&mut catalog)?;
        if write {
            catalog.save(&file)?;
        }
        Ok(result)
    })();
    // Closing alone may leave flock held by a concurrent fork until exec.
    // Release on validation / write errors too, without retrying real contention.
    lock.unlock().context("Unlocking workspace list")?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionPane;
    use fyler_core::{PaneId, PaneLayout, pane::TabDetails};
    use std::collections::BTreeMap;
    fn snapshot(root: &Path) -> SessionState {
        let id = PaneId::new(8);
        SessionState {
            layout: PaneLayout::leaf(id),
            active: id,
            secondary: None,
            window: None,
            panes: BTreeMap::from([(
                id,
                SessionPane {
                    root: root.to_owned(),
                    tab: TabDetails {
                        title: "作業".into(),
                        pinned: true,
                        preview: true,
                        preview_width: 2,
                    },
                    cursor: None,
                    collapsed: vec![],
                    expanded: vec![],
                    scan_options: Default::default(),
                },
            )]),
        }
    }
    #[test]
    fn catalog_releases_after_an_error_but_refuses_a_second_writer() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        assert!(
            with_catalog(dir, true, |_| -> Result<()> {
                assert!(with_catalog(dir, true, |_| Ok(())).is_err());
                bail!("simulated validation failure")
            })
            .is_err()
        );
        with_catalog(dir, true, |_| Ok(()))
    }

    #[test]
    fn explicit_catalog_updates_preserve_order_and_refuse_silent_overwrites() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let save = |name: &str| {
            with_catalog(dir, true, |c| {
                c.edit("save", name, false, Some(snapshot(dir)))
            })
        };
        save("作業 1")?;
        save("Control")?;
        let original = fs::read(dir.join("workspaces.toml"))?;
        assert!(save("control").is_err());
        assert!(with_catalog(dir, true, |c| c.edit("delete", "Control", false, None)).is_err());
        assert_eq!(original, fs::read(dir.join("workspaces.toml"))?);
        with_catalog(dir, true, |c| {
            c.edit("copy", "作業 1 -> B", false, None)?;
            c.edit("up", "B", false, None)?;
            c.edit("rename", "B -> A", false, None)?;
            c.edit("delete", "Control", true, None)
        })?;
        with_catalog(dir, false, |c| {
            assert_eq!(c.list(), ["作業 1", "A"]);
            assert_eq!(c.get("a")?, snapshot(dir));
            Ok(())
        })
    }
    #[test]
    fn concurrent_writer_and_unknown_schema_never_replace_prior_assets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        with_catalog(dir, false, |_| {
            assert!(with_catalog(dir, true, |_| Ok(())).is_err());
            Ok(())
        })?;
        let path = dir.join("workspaces.toml");
        fs::write(&path, "version=9")?;
        assert!(with_catalog(dir, true, |_| Ok(())).is_err());
        assert_eq!(fs::read_to_string(path)?, "version=9");
        Ok(())
    }
}
