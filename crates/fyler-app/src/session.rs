//! 正常終了時に保存する、安全な表示セッション状態。
//!
//! dirty bufferや実行中operationは含めず、pane layout・root・表示hintだけを
//! version付きTOMLとしてatomic temp + renameで永続化する。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use fyler_core::WindowGeometry;
use fyler_core::options::{SortKey, SortOrder};
use fyler_core::pane::{PaneId, PaneLayout, SplitDirection, Tab};
use fyler_core::path::TreePath;
use fyler_fsops::scan::ScanOptions;

use crate::config;
pub mod named;
use fyler_core::pane::TabDetails;

const SESSION_FILE: &str = "session.toml";
const RECOVERED_SESSION_FILE: &str = "session.recovered.toml";
const SESSION_VERSION: i64 = 1;
pub const MAX_SESSION_PANES: usize = 4;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq)]
pub struct SessionState {
    pub layout: PaneLayout,
    pub active: PaneId,
    pub panes: BTreeMap<PaneId, SessionPane>,
    pub window: Option<WindowGeometry>,
    pub secondary: Option<Secondary>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Secondary {
    pub members: BTreeSet<PaneId>,
    pub geometry: Option<WindowGeometry>,
}

impl Secondary {
    pub fn fits(&self, layout: &PaneLayout) -> bool {
        !self.members.is_empty()
            && self.members.len() < layout.leaves().len()
            && self.members.iter().all(|id| {
                layout.contains(*id)
                    && layout
                        .visible(*id)
                        .leaves()
                        .iter()
                        .all(|p| self.members.contains(p))
            })
            && self.geometry.is_none_or(|geometry| geometry.is_valid())
    }
}

// No process IDs, HWNDs, live buffers or jobs are persisted. Suspended
// membership is used only for normal exit directly after rejoining windows.
type Geometry = std::sync::Arc<std::sync::Mutex<Option<WindowGeometry>>>;
#[derive(Default, Clone)]
pub struct WindowBook {
    pub primary: Geometry,
    pub secondary: Geometry,
    members: std::sync::Arc<std::sync::Mutex<(BTreeSet<PaneId>, bool)>>,
    #[cfg(any(test, windows))]
    visible_focus: std::sync::Arc<std::sync::Mutex<[Option<PaneId>; 2]>>,
}
impl WindowBook {
    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub fn project(&self, members: BTreeSet<PaneId>, suspended: bool) {
        if let Ok(mut state) = self.members.lock() {
            *state = (members, suspended)
        }
    }
    #[cfg(any(windows, test))]
    pub fn has_live_secondary(&self) -> bool {
        self.members
            .lock()
            .map_or(true, |state| !state.1 && !state.0.is_empty())
    }

    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub fn present_focus(&self, primary: PaneId, secondary: Option<PaneId>) {
        if let Ok(mut focus) = self.visible_focus.lock() {
            *focus = [Some(primary), secondary];
        }
    }

    #[cfg(any(test, windows))]
    pub fn external_focus(
        &self,
        layout: &PaneLayout,
        recent: PaneId,
        on_foreground_monitor: impl Fn(WindowGeometry) -> bool,
    ) -> PaneId {
        let Ok(focus) = self.visible_focus.lock().map(|f| *f) else {
            return recent;
        };
        let secondary = self.has_live_secondary();
        let same_monitor: Vec<_> = [(&self.primary, focus[0]), (&self.secondary, focus[1])]
            .into_iter()
            .enumerate()
            .filter_map(|(i, (geometry, id))| {
                let id = id?;
                if (i == 1 && !secondary) || !layout.contains(id) {
                    return None;
                }
                geometry
                    .lock()
                    .ok()
                    .and_then(|window| *window)
                    .filter(|geometry| on_foreground_monitor(*geometry))
                    .map(|_| id)
            })
            .collect();
        if same_monitor.iter().any(|&id| {
            self.tab_scope(layout, id)
                .is_some_and(|scope| scope.contains(&recent))
        }) {
            recent
        } else {
            same_monitor.first().copied().unwrap_or(recent)
        }
    }

    // Resolve whole tabs against the last projection. New split siblings
    // inherit their tab's owner even before the GUI has published its layout.
    // Saved shutdown-only membership must not affect a rejoined desktop.
    pub fn tab_scope(&self, layout: &PaneLayout, source: PaneId) -> Option<BTreeSet<PaneId>> {
        let membership = self.members.lock().ok()?;
        let detached = if membership.1 {
            BTreeSet::new()
        } else {
            membership.0.clone()
        };
        drop(membership);
        crate::window_layout::tab_scope(layout, source, &detached)
    }

    pub fn capture(&self, mut state: SessionState, shutdown: bool) -> SessionState {
        if let Ok(primary) = self.primary.lock() {
            state.window = state.window.or(*primary)
        }
        if let Ok(membership) = self.members.lock()
            && (shutdown || !membership.1)
        {
            let group = Secondary {
                members: membership.0.clone(),
                geometry: self.secondary.lock().ok().and_then(|g| *g),
            };
            if group.fits(&state.layout) {
                state.secondary = Some(group)
            }
        }
        state
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPane {
    pub tab: TabDetails,
    pub root: PathBuf,
    pub cursor: Option<TreePath>,
    pub collapsed: Vec<TreePath>,
    /// Loaded and expanded directories. Required to restore lazy baseline coverage without
    /// persisting a directory listing.
    pub expanded: Vec<TreePath>,
    pub scan_options: ScanOptions,
}

pub struct LoadedSession {
    pub state: Option<SessionState>,
    pub warning: Option<String>,
}

pub fn load() -> anyhow::Result<LoadedSession> {
    load_from(&config::config_dir()?)
}

fn load_from(directory: &Path) -> anyhow::Result<LoadedSession> {
    let primary = directory.join(SESSION_FILE);
    match load_session_file(&primary)? {
        Some(Ok(state)) => Ok(LoadedSession {
            state: Some(state),
            warning: None,
        }),
        Some(Err(error)) => {
            let recovery = directory.join(RECOVERED_SESSION_FILE);
            match load_session_file(&recovery)? {
                Some(Ok(state)) => Ok(LoadedSession {
                    state: Some(state),
                    warning: Some(format!("Restored the session from {}. The unreadable session was preserved at {}.", recovery.display(), primary.display())),
                }),
                Some(Err(recovery_error)) => Err(recovery_error).context(format!("Both session files were preserved. The primary session could not be read ({error:#})")),
                None => Err(error).context(format!("The original session was preserved at {}. New sessions will use {}.", primary.display(), recovery.display())),
            }
        }
        None => Ok(LoadedSession {
            state: None,
            warning: None,
        }),
    }
}

fn load_session_file(path: &Path) -> anyhow::Result<Option<anyhow::Result<SessionState>>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", path.display()));
        }
    };
    let session = std::str::from_utf8(&bytes)
        .context("Session is not UTF-8")
        .and_then(parse)
        .with_context(|| format!("Invalid session file {}", path.display()));
    Ok(Some(session))
}

pub fn save(state: &SessionState) -> anyhow::Result<()> {
    save_to(&config::config_dir()?, state)
}

fn save_to(directory: &Path, state: &SessionState) -> anyhow::Result<()> {
    validate(state)?;
    fs::create_dir_all(directory)
        .with_context(|| format!("Failed to create {}", directory.display()))?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("session.lock"))?;
    lock.try_lock()
        .context("Session is busy; keeping the existing session")?;
    let result = (|| {
        let mut destination = directory.join(SESSION_FILE);
        if load_session_file(&destination)?.is_some_and(|session| session.is_err()) {
            destination = directory.join(RECOVERED_SESSION_FILE);
            if let Some(Err(error)) = load_session_file(&destination)? {
                return Err(error).context("Preserved both unreadable session files");
            }
        }
        let contents = encode(state)?.to_string();
        atomic_write(&destination, &contents)
    })();
    lock.unlock().context("Unlock session storage")?;
    result
}

pub(super) fn atomic_write(destination: &Path, contents: &str) -> anyhow::Result<()> {
    let directory = destination
        .parent()
        .context("session destination has no parent directory")?;
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!("session.{}-{sequence}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&temporary)
        .with_context(|| format!("Failed to create {}", temporary.display()))?;
    let result = (|| -> anyhow::Result<()> {
        file.write_all(contents.as_bytes())
            .with_context(|| format!("Failed to write {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to sync {}", temporary.display()))?;
        drop(file);
        fs::rename(&temporary, destination).with_context(|| {
            format!(
                "Failed to atomically replace {} with {}",
                destination.display(),
                temporary.display()
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn encode(state: &SessionState) -> anyhow::Result<toml::Table> {
    let mut table = toml::Table::new();
    table.insert("version".to_owned(), toml::Value::Integer(SESSION_VERSION));
    table.insert("active".to_owned(), pane_id_value(state.active)?);
    // Preserve the v1 layout for readers without tabs. The optional tab
    // array contains only layout and focus, never buffer contents.
    table.insert(
        "layout".to_owned(),
        encode_layout(state.layout.visible(state.active))?,
    );
    if let PaneLayout::Tabs(tabs) = &state.layout {
        let values = tabs
            .iter()
            .map(|tab| -> anyhow::Result<_> {
                let mut record = toml::Table::new();
                record.insert("layout".into(), encode_layout(&tab.layout)?);
                record.insert("active".into(), pane_id_value(tab.active)?);
                Ok(toml::Value::Table(record))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        table.insert("tabs".into(), toml::Value::Array(values));
    }
    if let Some(window) = state.window {
        table.insert("window".to_owned(), encode_window(window));
    }
    if let Some(group) = &state.secondary {
        let mut second = toml::Table::new();
        second.insert(
            "members".to_owned(),
            toml::Value::Array(
                group
                    .members
                    .iter()
                    .copied()
                    .map(pane_id_value)
                    .collect::<anyhow::Result<_>>()?,
            ),
        );
        if let Some(geometry) = group.geometry {
            second.insert("window".into(), encode_window(geometry));
        }
        table.insert("secondary".into(), toml::Value::Table(second));
    }
    let panes = state
        .panes
        .iter()
        .map(|(id, pane)| {
            let mut value = toml::Table::new();
            value.insert("id".to_owned(), pane_id_value(*id)?);
            value.insert("root".to_owned(), path_value(&pane.root)?);
            if !pane.tab.title.is_empty() {
                value.insert("title".into(), pane.tab.title.clone().into());
            }
            if pane.tab.pinned {
                value.insert("pinned".into(), true.into());
            }
            if pane.tab.preview {
                value.insert("preview".into(), true.into());
            }
            if pane.tab.preview_width != 0 {
                value.insert(
                    "preview_width".into(),
                    i64::from(pane.tab.preview_width).into(),
                );
            }
            if let Some(cursor) = &pane.cursor {
                value.insert("cursor".to_owned(), tree_path_value(cursor));
            }
            value.insert("collapsed".to_owned(), tree_paths_value(&pane.collapsed));
            value.insert("expanded".to_owned(), tree_paths_value(&pane.expanded));
            value.insert(
                "show_hidden".to_owned(),
                toml::Value::Boolean(pane.scan_options.show_hidden),
            );
            value.insert(
                "sort".to_owned(),
                toml::Value::String(
                    match pane.scan_options.sort {
                        SortOrder::DirsFirst => "dirs_first",
                        SortOrder::Mixed => "mixed",
                    }
                    .to_owned(),
                ),
            );
            value.insert(
                "sort_key".to_owned(),
                toml::Value::String(
                    match pane.scan_options.key {
                        SortKey::Name => "name",
                        SortKey::Date => "date",
                        SortKey::Size => "size",
                        SortKey::Extension => "ext",
                    }
                    .to_owned(),
                ),
            );
            value.insert(
                "sort_reverse".to_owned(),
                toml::Value::Boolean(pane.scan_options.reverse),
            );
            Ok(toml::Value::Table(value))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    table.insert("panes".to_owned(), toml::Value::Array(panes));
    Ok(table)
}

fn parse(source: &str) -> anyhow::Result<SessionState> {
    let table = source.parse::<toml::Table>().context("Invalid TOML")?;
    let version = required(&table, "version")?
        .as_integer()
        .context("version must be an integer")?;
    if version != SESSION_VERSION {
        bail!("Unsupported session schema version: {version}");
    }
    let mut layout = parse_layout(required(&table, "layout")?)?;
    if let Some(values) = table.get("tabs") {
        let tabs = values
            .as_array()
            .context("tabs must be an array")?
            .iter()
            .map(|value| -> anyhow::Result<_> {
                let record = value.as_table().context("invalid tab record")?;
                let layout = parse_layout(required(record, "layout")?)?;
                let active = parse_pane_id(required(record, "active")?)?;
                Ok(Tab { layout, active })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let grouped = PaneLayout::from_tabs(tabs).context("invalid tab focus or duplicate pane")?;
        let active = parse_pane_id(required(&table, "active")?)?;
        if grouped.visible(active) != &layout {
            bail!("active tab and fallback layout disagree");
        }
        layout = grouped;
    } else {
        layout = limit_layout(&layout, MAX_SESSION_PANES).context("layout contains no panes")?;
    }
    let retained = layout.leaves().into_iter().collect::<BTreeSet<_>>();

    let pane_values = required(&table, "panes")?
        .as_array()
        .context("panes must be an array")?;
    let mut panes = BTreeMap::new();
    for value in pane_values {
        let pane_table = value.as_table().context("each pane must be a table")?;
        let id = parse_pane_id(required(pane_table, "id")?)?;
        if !retained.contains(&id) {
            continue;
        }
        let root = PathBuf::from(
            required(pane_table, "root")?
                .as_str()
                .context("pane root must be a string")?,
        );
        if !root.is_absolute() {
            bail!("pane root must be absolute: {}", root.display());
        }
        let cursor = pane_table.get("cursor").map(parse_tree_path).transpose()?;
        let collapsed = parse_tree_paths(pane_table.get("collapsed"))?;
        let expanded = parse_tree_paths(pane_table.get("expanded"))?;
        let show_hidden = optional_bool(pane_table, "show_hidden", false)?;
        let sort = match optional_str(pane_table, "sort", "dirs_first")? {
            "dirs_first" => SortOrder::DirsFirst,
            "mixed" => SortOrder::Mixed,
            value => bail!("Invalid pane sort value: {value}"),
        };
        let key = match optional_str(pane_table, "sort_key", "name")? {
            "name" => SortKey::Name,
            "date" => SortKey::Date,
            "size" => SortKey::Size,
            "ext" => SortKey::Extension,
            value => bail!("Invalid pane sort_key value: {value}"),
        };
        let reverse = optional_bool(pane_table, "sort_reverse", false)?;
        if panes
            .insert(
                id,
                SessionPane {
                    tab: TabDetails {
                        title: optional_str(pane_table, "title", "")?.to_owned(),
                        pinned: optional_bool(pane_table, "pinned", false)?,
                        preview: optional_bool(pane_table, "preview", false)?,
                        preview_width: pane_table
                            .get("preview_width")
                            .map(|v| {
                                v.as_integer()
                                    .and_then(|n| i8::try_from(n).ok())
                                    .context("invalid preview width")
                            })
                            .transpose()?
                            .unwrap_or(0),
                    },
                    root,
                    cursor,
                    collapsed,
                    expanded,
                    scan_options: ScanOptions {
                        show_hidden,
                        sort,
                        key,
                        reverse,
                    },
                },
            )
            .is_some()
        {
            bail!("Duplicate pane id: {id}");
        }
    }
    if panes.keys().copied().collect::<BTreeSet<_>>() != retained {
        bail!("layout and pane records do not contain the same pane IDs");
    }
    let requested_active = parse_pane_id(required(&table, "active")?)?;
    let active = if retained.contains(&requested_active) {
        requested_active
    } else {
        *retained.first().context("session contains no panes")?
    };
    let window = table.get("window").map(parse_window).transpose()?;
    let secondary = table
        .get("secondary")
        .map(|value| -> anyhow::Result<Secondary> {
            let data = value
                .as_table()
                .context("secondary window must be a table")?;
            let ids = required(data, "members")?
                .as_array()
                .context("members must be a pane list")?;
            let members = ids
                .iter()
                .map(parse_pane_id)
                .collect::<anyhow::Result<BTreeSet<_>>>()?;
            if members.len() != ids.len() {
                bail!("duplicate secondary pane")
            }
            Ok(Secondary {
                members,
                geometry: data.get("window").map(parse_window).transpose()?,
            })
        })
        .transpose()?;
    let state = SessionState {
        secondary,
        layout,
        active,
        panes,
        window,
    };
    validate(&state)?;
    Ok(state)
}

fn validate(state: &SessionState) -> anyhow::Result<()> {
    for pane in state.panes.values() {
        if pane.tab.title.chars().count() > 80
            || pane.tab.title.chars().any(char::is_control)
            || !(-3..=4).contains(&pane.tab.preview_width)
        {
            bail!("invalid tab preferences");
        }
    }
    let leaves = state.layout.leaves();
    if leaves.is_empty() || leaves.len() > MAX_SESSION_PANES {
        bail!("session must contain 1 to {MAX_SESSION_PANES} panes");
    }
    let leaf_set = leaves.iter().copied().collect::<BTreeSet<_>>();
    if leaf_set.len() != leaves.len() {
        bail!("layout contains duplicate pane IDs");
    }
    if leaf_set != state.panes.keys().copied().collect() {
        bail!("layout and pane records do not contain the same pane IDs");
    }
    if !leaf_set.contains(&state.active) {
        bail!("active pane is not present in layout");
    }
    if state
        .secondary
        .as_ref()
        .is_some_and(|s| !s.fits(&state.layout))
    {
        bail!("secondary window must contain complete tabs and leave a primary tab")
    }
    if state.window.is_some_and(|window| !window.is_valid()) {
        bail!("session window geometry is invalid");
    }
    Ok(())
}
fn encode_window(window: WindowGeometry) -> toml::Value {
    let mut table = toml::Table::new();
    table.insert(
        "inner_width".to_owned(),
        toml::Value::Float(f64::from(window.inner_width)),
    );
    table.insert(
        "inner_height".to_owned(),
        toml::Value::Float(f64::from(window.inner_height)),
    );
    table.insert(
        "outer_x".to_owned(),
        toml::Value::Float(f64::from(window.outer_x)),
    );
    table.insert(
        "outer_y".to_owned(),
        toml::Value::Float(f64::from(window.outer_y)),
    );
    table.insert(
        "maximized".to_owned(),
        toml::Value::Boolean(window.maximized),
    );
    table.insert(
        "scale".to_owned(),
        toml::Value::Float(f64::from(window.scale)),
    );
    toml::Value::Table(table)
}

fn parse_window(value: &toml::Value) -> anyhow::Result<WindowGeometry> {
    let table = value.as_table().context("window must be a table")?;
    WindowGeometry::new(
        required_number(table, "inner_width")?,
        required_number(table, "inner_height")?,
        required_number(table, "outer_x")?,
        required_number(table, "outer_y")?,
        required(table, "maximized")?
            .as_bool()
            .context("window maximized must be a boolean")?,
        // 後方互換レイヤは持たない: 旧session.toml(scaleなし)はここで失敗し、
        // 既存の「復元できず警告して新規開始」経路に乗る(既定値を埋めない)。
        required_number(table, "scale")?,
    )
    .context("window geometry contains invalid values")
}

fn required_number(table: &toml::Table, key: &str) -> anyhow::Result<f32> {
    match required(table, key)? {
        toml::Value::Float(value) => Ok(*value as f32),
        toml::Value::Integer(value) => Ok(*value as f32),
        _ => bail!("window {key} must be a number"),
    }
}

pub fn retain_available_layout(
    layout: &PaneLayout,
    available: &BTreeSet<PaneId>,
) -> Option<PaneLayout> {
    match layout {
        PaneLayout::Tabs(tabs) => PaneLayout::from_tabs(
            tabs.iter()
                .filter_map(|tab| {
                    let layout = retain_available_layout(&tab.layout, available)?;
                    let active = if layout.contains(tab.active) {
                        tab.active
                    } else {
                        *layout.leaves().first()?
                    };
                    Some(Tab { layout, active })
                })
                .collect(),
        ),
        PaneLayout::Leaf(id) => available.contains(id).then_some(PaneLayout::Leaf(*id)),
        PaneLayout::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            match (
                retain_available_layout(first, available),
                retain_available_layout(second, available),
            ) {
                (Some(first), Some(second)) => Some(PaneLayout::Split {
                    direction: *direction,
                    ratio: *ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(child), None) | (None, Some(child)) => Some(child),
                (None, None) => None,
            }
        }
    }
}

fn limit_layout(layout: &PaneLayout, max: usize) -> Option<PaneLayout> {
    let available = layout
        .leaves()
        .into_iter()
        .take(max)
        .collect::<BTreeSet<_>>();
    retain_available_layout(layout, &available)
}

fn encode_layout(layout: &PaneLayout) -> anyhow::Result<toml::Value> {
    let mut table = toml::Table::new();
    match layout {
        PaneLayout::Tabs(_) => bail!("Tabs cannot be nested in a split"),
        PaneLayout::Leaf(id) => {
            table.insert("kind".to_owned(), toml::Value::String("leaf".to_owned()));
            table.insert("pane".to_owned(), pane_id_value(*id)?);
        }
        PaneLayout::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            table.insert("kind".to_owned(), toml::Value::String("split".to_owned()));
            table.insert(
                "direction".to_owned(),
                toml::Value::String(
                    match direction {
                        SplitDirection::Horizontal => "horizontal",
                        SplitDirection::Vertical => "vertical",
                    }
                    .to_owned(),
                ),
            );
            table.insert("ratio".to_owned(), toml::Value::Float(f64::from(*ratio)));
            table.insert("first".to_owned(), encode_layout(first)?);
            table.insert("second".to_owned(), encode_layout(second)?);
        }
    }
    Ok(toml::Value::Table(table))
}

fn parse_layout(value: &toml::Value) -> anyhow::Result<PaneLayout> {
    let table = value.as_table().context("layout node must be a table")?;
    match required(table, "kind")?
        .as_str()
        .context("layout kind must be a string")?
    {
        "leaf" => Ok(PaneLayout::Leaf(parse_pane_id(required(table, "pane")?)?)),
        "split" => {
            let direction = match required(table, "direction")?
                .as_str()
                .context("split direction must be a string")?
            {
                "horizontal" => SplitDirection::Horizontal,
                "vertical" => SplitDirection::Vertical,
                value => bail!("Invalid split direction: {value}"),
            };
            let ratio = match required(table, "ratio")? {
                toml::Value::Float(value) => *value as f32,
                toml::Value::Integer(value) => *value as f32,
                _ => bail!("split ratio must be a number"),
            };
            if !ratio.is_finite() || ratio <= 0.0 || ratio >= 1.0 {
                bail!("split ratio must be between 0 and 1");
            }
            Ok(PaneLayout::Split {
                direction,
                ratio,
                first: Box::new(parse_layout(required(table, "first")?)?),
                second: Box::new(parse_layout(required(table, "second")?)?),
            })
        }
        value => bail!("Invalid layout kind: {value}"),
    }
}

fn required<'a>(table: &'a toml::Table, key: &str) -> anyhow::Result<&'a toml::Value> {
    table
        .get(key)
        .with_context(|| format!("Missing required field: {key}"))
}

fn pane_id_value(id: PaneId) -> anyhow::Result<toml::Value> {
    Ok(toml::Value::Integer(
        i64::try_from(id.get()).context("pane id is too large")?,
    ))
}

fn parse_pane_id(value: &toml::Value) -> anyhow::Result<PaneId> {
    let value = value.as_integer().context("pane id must be an integer")?;
    let value = u64::try_from(value).context("pane id must be positive")?;
    if value == 0 {
        bail!("pane id must be positive");
    }
    Ok(PaneId::new(value))
}

fn path_value(path: &Path) -> anyhow::Result<toml::Value> {
    Ok(toml::Value::String(
        path.to_str()
            .context("session paths must be Unicode")?
            .to_owned(),
    ))
}

fn tree_path_value(path: &TreePath) -> toml::Value {
    toml::Value::Array(
        path.components()
            .iter()
            .cloned()
            .map(toml::Value::String)
            .collect(),
    )
}

fn tree_paths_value(paths: &[TreePath]) -> toml::Value {
    toml::Value::Array(paths.iter().map(tree_path_value).collect())
}

fn parse_tree_path(value: &toml::Value) -> anyhow::Result<TreePath> {
    let components = value
        .as_array()
        .context("tree path must be an array")?
        .iter()
        .map(|component| {
            let component = component
                .as_str()
                .context("path component must be a string")?;
            if component.is_empty() || component.contains('/') || component.contains('\\') {
                bail!("Invalid tree path component: {component:?}");
            }
            Ok(component.to_owned())
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(TreePath::from_components(components))
}

fn parse_tree_paths(value: Option<&toml::Value>) -> anyhow::Result<Vec<TreePath>> {
    value
        .map(|value| {
            value
                .as_array()
                .context("tree path list must be an array")?
                .iter()
                .map(parse_tree_path)
                .collect()
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

fn optional_bool(table: &toml::Table, key: &str, default: bool) -> anyhow::Result<bool> {
    table
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .with_context(|| format!("{key} must be a boolean"))
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

fn optional_str<'a>(
    table: &'a toml::Table,
    key: &str,
    default: &'a str,
) -> anyhow::Result<&'a str> {
    table
        .get(key)
        .map(|value| {
            value
                .as_str()
                .with_context(|| format!("{key} must be a string"))
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn absolute_root(name: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!(r"C:\{name}"))
        } else {
            PathBuf::from(format!("/tmp/{name}"))
        }
    }

    fn pane(root: &str) -> SessionPane {
        SessionPane {
            tab: Default::default(),
            root: PathBuf::from(root),
            cursor: Some(TreePath::from_components(["日本語", "file.txt"])),
            collapsed: vec![TreePath::parse("src/nested")],
            expanded: vec![TreePath::parse("src")],
            scan_options: ScanOptions {
                show_hidden: true,
                sort: SortOrder::Mixed,
                key: SortKey::Date,
                reverse: true,
            },
        }
    }

    #[test]
    fn tabs_roundtrip_keep_legacy_layout_and_restore_surviving_splits() {
        let [a, b, c] = [1, 2, 3].map(PaneId::new);
        let layout = PaneLayout::leaf(a)
            .split(a, SplitDirection::Vertical, b)
            .unwrap()
            .with_tab(b, c)
            .unwrap();
        let state = SessionState {
            active: c,
            layout,
            panes: BTreeMap::from([
                (a, pane(absolute_root("alpha").to_str().unwrap())),
                (b, pane(absolute_root("beta").to_str().unwrap())),
                (c, pane(absolute_root("gamma").to_str().unwrap())),
            ]),
            secondary: None,
            window: None,
        };
        let mut encoded = encode(&state).unwrap();
        assert_eq!(parse(&encoded.to_string()).unwrap(), state);
        let book = WindowBook::default();
        *book.secondary.lock().unwrap() = WindowGeometry::new(840., 660., -900., 50., true, 1.5);
        book.project(BTreeSet::from([a, b]), false);
        let paired = book.capture(state.clone(), false);
        assert_eq!(
            paired.secondary.as_ref().unwrap().members,
            BTreeSet::from([a, b])
        );
        assert_eq!(
            parse(&encode(&paired).unwrap().to_string()).unwrap(),
            paired
        );
        book.project(BTreeSet::from([a, b]), true);
        assert_eq!(book.capture(state.clone(), false), state);
        assert_eq!(book.capture(state.clone(), true), paired);
        for members in [vec![a], vec![a, b, c], vec![PaneId::new(99)], vec![]] {
            let mut invalid = paired.clone();
            invalid.secondary.as_mut().unwrap().members = members.into_iter().collect();
            assert!(validate(&invalid).is_err());
            assert!(parse(&encode(&invalid).unwrap().to_string()).is_err());
        }
        let partial = retain_available_layout(&state.layout, &BTreeSet::from([a, c])).unwrap();
        assert_eq!(partial.sibling_leaf(c), Some(a));
        encoded.remove("tabs");
        let old = parse(&encoded.to_string()).unwrap();
        assert_eq!(old.layout, PaneLayout::leaf(c));
        assert_eq!(old.panes.len(), 1);
    }

    #[test]
    fn nested_layout_and_pane_state_roundtrip() {
        let one = PaneId::new(1);
        let two = PaneId::new(2);
        let three = PaneId::new(3);
        let layout = PaneLayout::Split {
            direction: SplitDirection::Vertical,
            ratio: 0.35,
            first: Box::new(PaneLayout::Leaf(one)),
            second: Box::new(PaneLayout::Split {
                direction: SplitDirection::Horizontal,
                ratio: 0.7,
                first: Box::new(PaneLayout::Leaf(two)),
                second: Box::new(PaneLayout::Leaf(three)),
            }),
        };
        let state = SessionState {
            layout,
            active: two,
            panes: BTreeMap::from([
                (one, pane(absolute_root("日本語").to_str().unwrap())),
                (two, pane("//server/share/長い path")),
                (three, pane(absolute_root("three").to_str().unwrap())),
            ]),
            secondary: None,
            window: WindowGeometry::new(1280.0, 720.0, 30.0, 40.0, true, 1.25),
        };
        let encoded = encode(&state).unwrap().to_string();
        assert_eq!(parse(&encoded).unwrap(), state);
    }

    #[test]
    fn window_geometry_without_scale_is_rejected_not_defaulted() {
        // 旧session.toml(scale導入前)にscaleキーを足す後方互換レイヤは持たない。
        // parseは失敗し、呼び出し側の「復元できず警告して新規開始」経路に乗る。
        let root = if cfg!(windows) {
            "C:/root"
        } else {
            "/tmp/root"
        };
        let source = format!(
            r#"
version = 1
active = 1

[layout]
kind = "leaf"
pane = 1

[window]
inner_width = 1280.0
inner_height = 720.0
outer_x = 30.0
outer_y = 40.0
maximized = true

[[panes]]
id = 1
root = "{root}"
"#
        );
        let error = parse(&source).unwrap_err().to_string();
        assert!(error.contains("scale"), "unexpected error: {error}");
    }

    #[test]
    fn unknown_version_and_truncated_data_are_rejected() {
        assert!(
            parse("version = 99")
                .unwrap_err()
                .to_string()
                .contains("Unsupported")
        );
        assert!(parse("version = 1\nactive = 1").is_err());
    }

    #[test]
    fn layout_above_limit_is_pruned_during_parse() {
        let ids = (1..=5).map(PaneId::new).collect::<Vec<_>>();
        let mut layout = PaneLayout::Leaf(ids[0]);
        for (index, id) in ids.iter().copied().enumerate().skip(1) {
            layout = layout
                .split(ids[index - 1], SplitDirection::Vertical, id)
                .unwrap();
        }
        let state = SessionState {
            layout,
            active: ids[4],
            panes: ids
                .iter()
                .copied()
                .map(|id| (id, pane(absolute_root(&id.to_string()).to_str().unwrap())))
                .collect(),
            secondary: None,
            window: None,
        };
        let parsed = parse(&encode(&state).unwrap().to_string()).unwrap();
        assert_eq!(parsed.layout.leaves(), ids[..4]);
        assert_eq!(parsed.panes.len(), 4);
        assert_eq!(parsed.active, ids[0]);
    }

    #[test]
    fn one_two_and_four_pane_layouts_roundtrip() {
        for pane_count in [1_u64, 2, 4] {
            let ids = (1..=pane_count).map(PaneId::new).collect::<Vec<_>>();
            let mut layout = PaneLayout::Leaf(ids[0]);
            for (index, id) in ids.iter().copied().enumerate().skip(1) {
                layout = layout
                    .split(ids[index - 1], SplitDirection::Horizontal, id)
                    .unwrap();
            }
            let state = SessionState {
                layout,
                active: *ids.last().unwrap(),
                panes: ids
                    .iter()
                    .copied()
                    .map(|id| (id, pane(absolute_root(&id.to_string()).to_str().unwrap())))
                    .collect(),
                secondary: None,
                window: None,
            };
            assert_eq!(parse(&encode(&state).unwrap().to_string()).unwrap(), state);
        }
    }

    #[test]
    fn serialized_schema_contains_no_dirty_mode_dialog_or_inflight_state() {
        let id = PaneId::new(1);
        let state = SessionState {
            layout: PaneLayout::Leaf(id),
            active: id,
            panes: BTreeMap::from([(id, pane(absolute_root("clean").to_str().unwrap()))]),
            secondary: None,
            window: None,
        };
        let table = encode(&state).unwrap();
        let pane = table["panes"].as_array().unwrap()[0].as_table().unwrap();
        assert_eq!(
            pane.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "collapsed",
                "cursor",
                "expanded",
                "id",
                "root",
                "show_hidden",
                "sort",
                "sort_key",
                "sort_reverse",
            ])
        );
    }

    #[test]
    fn failed_atomic_replace_preserves_previous_session() {
        let directory = tempdir().unwrap();
        let destination = directory.path().join(SESSION_FILE);
        fs::create_dir(&destination).unwrap();
        let original = destination.join("previous");
        fs::write(&original, b"previous").unwrap();
        let result = atomic_write(&destination, "replacement");
        assert!(result.is_err());
        assert_eq!(fs::read(&original).unwrap(), b"previous");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn fallback_session_preserves_and_does_not_replace_unreadable_state() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join(SESSION_FILE);
        let fallback = directory.path().join(RECOVERED_SESSION_FILE);
        let corrupt = [0xff, 0xfe, 0x00];
        fs::write(&primary, corrupt).unwrap();
        assert!(load_from(directory.path()).is_err());

        let id = PaneId::new(1);
        let root = absolute_root("recovered");
        let state = SessionState {
            layout: PaneLayout::Leaf(id),
            active: id,
            panes: BTreeMap::from([(id, pane(root.to_str().unwrap()))]),
            secondary: None,
            window: None,
        };
        save_to(directory.path(), &state).unwrap();
        assert_eq!(fs::read(&primary).unwrap(), corrupt);
        let loaded = load_from(directory.path()).unwrap();
        assert_eq!(loaded.state, Some(state.clone()));
        assert!(loaded.warning.unwrap().contains(RECOVERED_SESSION_FILE));

        fs::write(&fallback, b"invalid as well").unwrap();
        assert!(save_to(directory.path(), &state).is_err());
        assert_eq!(fs::read(primary).unwrap(), corrupt);
        assert_eq!(fs::read(fallback).unwrap(), b"invalid as well");
    }
}

#[cfg(test)]
#[test]
fn external_focus_prefers_the_foreground_monitor_then_last_used_window() {
    let [a, b, c] = [1, 2, 3].map(PaneId::new);
    let layout = PaneLayout::leaf(a)
        .with_tab(a, b)
        .unwrap()
        .with_tab(b, c)
        .unwrap();
    let book = WindowBook::default();
    *book.primary.lock().unwrap() = WindowGeometry::new(400., 300., -240., 0., false, 1.25);
    *book.secondary.lock().unwrap() = WindowGeometry::new(400., 300., 960., 0., false, 1.5);
    book.present_focus(a, Some(c));
    book.project(BTreeSet::from([b, c]), false);
    let left = |geometry: WindowGeometry| geometry.physical_outer_rect().x < 0;
    let right = |geometry: WindowGeometry| geometry.physical_outer_rect().x >= 0;
    assert_eq!(book.external_focus(&layout, a, right), c);
    assert_eq!(book.external_focus(&layout, b, right), b);
    assert_eq!(book.external_focus(&layout, b, left), a);
    assert_eq!(book.external_focus(&layout, b, |_| false), b);
    book.project(BTreeSet::from([b, c]), true);
    assert_eq!(book.external_focus(&layout, a, right), a);
}
