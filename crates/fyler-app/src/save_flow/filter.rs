//! A non-persistent projection of expanded rows over the current pane. This path does
//! not read the global catalog or probe the filesystem on the input thread.
use super::*;
use anyhow::{Result, bail, ensure};
use fyler_core::tree::Projection;
use std::time::SystemTime;

#[derive(Default)]
pub(crate) struct Query {
    terms: Vec<String>,
    extensions: HashSet<String>,
    kinds: HashSet<EntryKind>,
    sizes: Vec<Comparison>,
    modified: Vec<Comparison>,
    created: Vec<Comparison>,
    accessed: Vec<Comparison>,
    hidden: HashSet<bool>,
    readonly: HashSet<bool>,
    system: HashSet<bool>,
    cloud: HashSet<bool>,
}

pub(crate) struct Comparison {
    op: &'static str,
    amount: u64,
}

impl Comparison {
    pub(crate) fn parse(value: &str, age: bool) -> Result<Self> {
        let (op, value) = [">=", "<=", "<", ">", "="]
            .into_iter()
            .find_map(|op| value.strip_prefix(op).map(|rest| (op, rest)))
            .unwrap_or(("=", value));
        let n = value.bytes().take_while(u8::is_ascii_digit).count();
        let number = value[..n].parse::<u64>().context("Expected an integer")?;
        let unit = match (age, &value[n..]) {
            (false, "" | "b") | (true, "s") => 1,
            (false, "kb" | "kib") => 1024,
            (false, "mb" | "mib") => 1024 * 1024,
            (false, "gb" | "gib") => 1024 * 1024 * 1024,
            (true, "m") => 60,
            (true, "h") => 3600,
            (true, "d") => 86400,
            _ => bail!("Invalid unit: use B/KB/MB/GB or age in s/m/h/d"),
        };
        Ok(Self {
            op,
            amount: number.checked_mul(unit).context("Number too large")?,
        })
    }
    pub(crate) fn matches(&self, n: u64) -> bool {
        match self.op {
            ">=" => n >= self.amount,
            "<=" => n <= self.amount,
            ">" => n > self.amount,
            "<" => n < self.amount,
            _ => n == self.amount,
        }
    }
}

impl Query {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        ensure!(raw.len() <= 2048, "Query too long");
        let mut q = Self::default();
        for word in raw.split_whitespace() {
            let word = word.to_lowercase();
            let Some((field, values)) = word.split_once(':') else {
                q.terms.push(word);
                continue;
            };
            for value in values.split(',') {
                ensure!(!value.is_empty(), "Missing value for {field}");
                match field {
                    "ext" => {
                        let ext = value.trim_start_matches('.');
                        ensure!(!ext.is_empty(), "Missing extension");
                        q.extensions.insert(ext.into());
                    }
                    "kind" | "type" => {
                        q.kinds.insert(match value {
                            "dir" | "folder" => EntryKind::Dir,
                            "file" => EntryKind::File,
                            "link" => EntryKind::Symlink,
                            _ => bail!("Use kind:file,dir,link"),
                        });
                    }
                    "cloud" | "hidden" | "readonly" | "system" => {
                        let flags = match field {
                            "hidden" => &mut q.hidden,
                            "readonly" => &mut q.readonly,
                            "system" => &mut q.system,
                            _ => &mut q.cloud,
                        };
                        flags.insert(
                            value
                                .parse()
                                .with_context(|| format!("Use {field}:true or {field}:false"))?,
                        );
                    }
                    "size" => q.sizes.push(Comparison::parse(value, false)?),
                    "age" | "modified" => q.modified.push(Comparison::parse(value, true)?),
                    "created" => q.created.push(Comparison::parse(value, true)?),
                    "accessed" => q.accessed.push(Comparison::parse(value, true)?),
                    _ => bail!("Unknown filter {field}"),
                }
            }
        }
        Ok(q)
    }

    #[cfg(any(test, all(windows, target_env = "msvc")))]
    pub(crate) fn has_metadata_filters(&self) -> bool {
        !self.sizes.is_empty()
            || !self.modified.is_empty()
            || !self.created.is_empty()
            || !self.accessed.is_empty()
            || !self.hidden.is_empty()
            || !self.readonly.is_empty()
            || !self.system.is_empty()
            || !self.cloud.is_empty()
    }

    pub(crate) fn matches_name(&self, name: &str, kind: EntryKind) -> bool {
        if !self.kinds.is_empty() && !self.kinds.contains(&kind) {
            return false;
        }
        if !self.extensions.is_empty() {
            if kind != EntryKind::File {
                return false;
            }
            let Some((stem, ext)) = name.rsplit_once('.') else {
                return false;
            };
            if stem.is_empty() {
                return false;
            }
            let extension_matches = if ext.bytes().all(|b| !b.is_ascii_uppercase() && b.is_ascii())
            {
                self.extensions.contains(ext)
            } else {
                self.extensions.contains(&ext.to_lowercase())
            };
            if !extension_matches {
                return false;
            }
        }
        if self.terms.is_empty() {
            return true;
        }
        let name = name.to_lowercase();
        self.terms.iter().all(|q| name.contains(q))
    }
    pub(crate) fn matches_metadata(
        &self,
        kind: EntryKind,
        meta: Option<&fyler_core::fileinfo::EntryMeta>,
        now: SystemTime,
    ) -> bool {
        let flag = |allowed: &HashSet<bool>, value: Option<bool>| {
            allowed.is_empty() || value.is_some_and(|v| allowed.contains(&v))
        };
        let age = |conditions: &[Comparison], time: Option<SystemTime>| {
            conditions.is_empty()
                || time
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|d| conditions.iter().any(|c| c.matches(d.as_secs())))
        };
        flag(&self.cloud, meta.map(|m| m.is_placeholder))
            && flag(&self.hidden, meta.map(|m| m.hidden))
            && flag(&self.readonly, meta.map(|m| m.readonly))
            && flag(&self.system, meta.and_then(|m| m.system))
            && age(&self.modified, meta.and_then(|m| m.modified))
            && age(&self.created, meta.and_then(|m| m.created))
            && age(&self.accessed, meta.and_then(|m| m.accessed))
            && (self.sizes.is_empty()
                || kind == EntryKind::File
                    && meta
                        .and_then(|m| m.size)
                        .is_some_and(|n| self.sizes.iter().any(|s| s.matches(n))))
    }
    fn project(
        &self,
        baseline: &BaselineTree,
        context: &EditContext,
        now: SystemTime,
    ) -> Projection {
        let mut scope = Projection::default();
        for entry in visible_entries(baseline, context) {
            if !self.matches_name(entry.path.name().unwrap_or_default(), entry.kind)
                || !self.matches_metadata(entry.kind, baseline.meta(entry.id), now)
            {
                continue;
            }
            // The parser uses indentation. Retain the exact parent chain,
            // but never grant mutation rights just to display that chain.
            let mut parent = entry.path.parent();
            while let Some(ancestor) = parent.as_ref().and_then(|p| baseline.get_by_path(p)) {
                if !scope.protected.insert(ancestor.id) {
                    break;
                }
                parent = ancestor.path.parent();
            }
            if entry.kind == EntryKind::File {
                scope.editable.insert(entry.id);
            } else {
                scope.protected.insert(entry.id);
            }
        }
        scope
    }
}
impl SaveController {
    pub fn filtered(&self) -> bool {
        self.context.projection.is_some()
    }

    // Bound editing to the displayed branches. Moving an entry between
    // folders needs the full unfiltered view.
    pub(super) fn outside_filter(&self, row: &fyler_core::tree::DesiredEntry) -> bool {
        let Some(scope) = &self.context.projection else {
            return false;
        };
        if let Some(id) = row.id {
            return !scope.contains(id)
                || !self.baseline.get(id).is_some_and(|entry| {
                    if scope.protected.contains(&id) {
                        fyler_pipeline::projection::unchanged_context(entry, row)
                    } else {
                        row.kind == EntryKind::File && entry.path.parent() == row.path.parent()
                    }
                });
        }
        // Unidentified rows can only add a root file. A directory with
        // no matching child is opaque during filtered recovery.
        row.kind != EntryKind::File || row.path.depth() != 1
    }

    /// Recovery opens an unfiltered view. Materialize every omitted sibling at
    /// its original depth, not at the end of the user's last edited subtree.
    /// The v1 checkpoint format and the full-view evidence check stay unchanged.
    pub(super) fn filtered_checkpoint(
        &self,
        scope: &Projection,
        lines: &[EditorLine],
    ) -> crate::dirty_checkpoint::Snapshot {
        let expanded = self
            .baseline
            .entries()
            .iter()
            .filter(|e| scope.contains(e.id))
            .filter_map(|e| e.path.parent().filter(|p| !p.is_root()))
            .collect::<BTreeSet<_>>();
        let mut all = Vec::new();
        let mut siblings = HashMap::<EntryId, Vec<EditorLine>>::new();
        let mut restored = vec![];
        for entry in self.baseline.entries() {
            let parent = entry.path.parent().filter(|p| !p.is_root());
            if parent.as_ref().is_some_and(|p| !expanded.contains(p)) {
                continue;
            }
            all.push(entry);
            if scope.contains(entry.id) {
                continue;
            }
            let row = entry_to_line(entry, &entry.path);
            if let Some(parent) = parent.and_then(|p| self.baseline.get_by_path(&p)) {
                siblings.entry(parent.id).or_default().push(row)
            } else {
                restored.push(row)
            }
        }
        // Protected parents must each be present once at the right path.
        // Otherwise the user's text is not an executable tree: recover it
        // as commented, deliberately invalid lines beside the pristine tree.
        let mut pending = scope.protected.clone();
        let shape = fyler_pipeline::parse::to_desired_tree(&fyler_pipeline::parse::parse(lines))
            .is_ok_and(|tree| {
                tree.entries.iter().all(|e| {
                    !self.outside_filter(e)
                        && e.id
                            .is_none_or(|id| !scope.protected.contains(&id) || pending.remove(&id))
                })
            })
            && pending.is_empty();
        if shape {
            for row in lines {
                restored.push(row.clone());
                if let PrefixParse::WithId { id, .. } =
                    fyler_core::grammar::split_id_prefix(&row.text)
                    && let Some(hidden) = siblings.remove(&id)
                {
                    restored.extend(hidden);
                }
            }
        }
        if !shape || !siblings.is_empty() {
            restored = all
                .iter()
                .map(|entry| entry_to_line(entry, &entry.path))
                .collect();
            restored.push(EditorLine::new(
                "/! Review filtered edits below. Reapply manually; these notes block saving.",
            ));
            restored.extend(
                lines
                    .iter()
                    .map(|row| EditorLine::new(format!("/! {}", row.text))),
            );
        }
        crate::dirty_checkpoint::Snapshot {
            root: self.root.clone(),
            rows: all
                .into_iter()
                .map(|e| (e.id, e.path.clone(), e.kind))
                .collect(),
            expanded: expanded.into_iter().collect(),
            lines: restored.into(),
        }
    }

    pub fn install_filter(
        &mut self,
        raw: &str,
        lock: impl FnOnce(u64) -> Result<bool>,
    ) -> Result<usize> {
        let snapshot = self.engine.snapshot();
        ensure!(
            self.is_idle()
                && !self.is_offline()
                && !snapshot.dirty
                && !self.transfer_rescan_pending,
            "Save or undo pending edits and wait for the current operation"
        );
        let mut next = self.context.clone();
        next.projection = None;
        next.projection = if raw.trim().is_empty() {
            None
        } else {
            Some(Arc::new(Query::parse(raw)?.project(
                &self.baseline,
                &next,
                SystemTime::now(),
            )))
        };
        let lines = baseline_to_lines(&self.baseline, &next);
        let count = lines.len();
        // Even a queued key not reflected in the snapshot must prevent replacement.
        let result = (|| {
            ensure!(
                lock(snapshot.changedtick)?,
                "The editor changed; kept the current view"
            );
            self.engine.send(EditorCommand::SetLines {
                lines,
                cursor_line: Some(0),
            })?;
            self.context = next;
            self.undo_draft = None;
            self.pending_cursor = None;
            Ok(count)
        })();
        // Also queued after a timeout in case the lock arrives late.
        let _ = self.engine.send(EditorCommand::SetModifiable(true));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribute_groups_require_known_metadata_and_keep_independent_time_axes() {
        use std::time::Duration;
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(360000);
        let meta = fyler_core::fileinfo::EntryMeta {
            hidden: true,
            system: Some(false),
            readonly: true,
            created: Some(now - Duration::from_secs(90000)),
            modified: Some(now - Duration::from_secs(7200)),
            accessed: Some(now - Duration::from_secs(20)),
            ..Default::default()
        };
        let matches = |raw: &str| {
            Query::parse(raw)
                .unwrap()
                .matches_metadata(EntryKind::File, Some(&meta), now)
        };
        assert!(matches(
            "created:>1d age:2h accessed:<1m hidden:true system:false readonly:false,true"
        ));
        assert!(!matches("modified:2h created:<1d"));
        assert!(!matches("accessed:<1m system:true"));
        assert!(!matches("hidden:false readonly:true"));
        let unknown = fyler_core::fileinfo::EntryMeta::default();
        for raw in ["system:false", "created:<3d", "accessed:>1h"] {
            assert!(!Query::parse(raw).unwrap().matches_metadata(
                EntryKind::File,
                Some(&unknown),
                now
            ));
        }
    }

    #[test]
    fn malformed_filters_never_fall_back_to_all_rows() {
        for raw in [
            "size:1TB",
            "size:",
            "age:35",
            "ext:.",
            "ext:txt,",
            "type:other",
            "hidden:maybe",
            "created:2",
            "readonly:1",
            "accessed:>3y",
            "system:",
            "size:18446744073709551615GB",
            "unknown:x",
        ] {
            assert!(Query::parse(raw).is_err(), "{raw}");
        }
        assert!(Comparison::parse(">=2kb", false).unwrap().matches(2048));
        assert!(!Comparison::parse("<2d", true).unwrap().matches(172800));
    }

    #[test]
    fn name_filters_preserve_extension_and_term_semantics() {
        let matches =
            |raw: &str, name: &str, kind| Query::parse(raw).unwrap().matches_name(name, kind);

        assert!(matches("ext:TXT", "report.TxT", EntryKind::File));
        assert!(matches("ext:gz", "archive.tar.GZ", EntryKind::File));
        assert!(!matches("ext:tar", "archive.tar.gz", EntryKind::File));
        assert!(!matches("ext:txt", ".txt", EntryKind::File));
        assert!(!matches("ext:txt", "report", EntryKind::File));
        assert!(!matches("ext:txt", "report.txt", EntryKind::Dir));
        assert!(!matches("ext:txt", "report.txt", EntryKind::Symlink));
        assert!(matches("ext:txt kind:file", "REPORT.txt", EntryKind::File));
        assert!(!matches("ext:txt kind:dir", "REPORT.txt", EntryKind::File));
        assert!(matches(
            "ext:txt report quarterly",
            "Quarterly-REPORT.txt",
            EntryKind::File
        ));
        assert!(!matches(
            "ext:txt report missing",
            "Quarterly-REPORT.txt",
            EntryKind::File
        ));
        assert!(matches("ext:ä", "report.Ä", EntryKind::File));
    }

    #[test]
    fn name_only_filters_do_not_require_metadata() {
        assert!(
            !Query::parse("ext:txt kind:file")
                .unwrap()
                .has_metadata_filters()
        );
        assert!(
            Query::parse("ext:txt size:>1kb")
                .unwrap()
                .has_metadata_filters()
        );
        assert!(Query::parse("hidden:false").unwrap().has_metadata_filters());
    }
}
