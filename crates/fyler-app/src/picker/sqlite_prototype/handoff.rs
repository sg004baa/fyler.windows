//! Generated picker result -> read-only preview / proposed navigation.
//! Nothing here starts a process, reuses a pane, or opens a workspace.
use super::*;
use fyler_fsops::preview::{Document, read_matching};

struct Selection {
    source: Arc<SearchCatalog>,
    target: PickerTarget,
    query: String,
    request_id: u64,
    lease_until: Instant,
}
impl Selection {
    fn from_row(source: Arc<SearchCatalog>, results: &GuiEvent, row: usize) -> Result<Self> {
        let GuiEvent::PickerResults {
            results,
            request_id,
            query,
            query_error: None,
            indexing: false,
            fresh_until: Some(lease_until),
            ..
        } = results
        else {
            bail!("Generated publication is incomplete")
        };
        let target = results
            .get(row)
            .context("No such generated hit")?
            .target
            .clone();
        ensure!(
            source.prototype.is_some() && source.owns(&target.root),
            "Generated hit was published by a different source"
        );
        ensure!(
            target.kind == EntryKind::File,
            "Only generated file hits can be selected"
        );
        Ok(Self {
            source,
            target,
            query: query.clone(),
            request_id: *request_id,
            lease_until: *lease_until,
        })
    }

    // Run this on a worker, before using a path. A caller must repeat the
    // check after asynchronous work, using its then-current request ID.
    fn verified_path(&self, latest: u64) -> Result<PathBuf> {
        ensure!(
            latest == self.request_id && Instant::now() < self.lease_until,
            "Generated result is no longer current"
        );
        let relative = self.target.path.to_string();
        ensure!(
            safe_relative(&relative)
                && self
                    .target
                    .path
                    .components()
                    .iter()
                    .all(|part| !part.contains('/')),
            "Invalid generated result"
        );
        let actual = self
            .source
            .check_selection(
                &self.target.root,
                &relative,
                self.target.kind,
                false,
                &self.query,
            )
            .context("Generated hit is no longer available")?;
        ensure!(
            actual == self.target.identity,
            "Generated result has been replaced"
        );
        Ok(self.target.path.to_fs_path(&self.target.root))
    }

    fn propose_reveal(&self, latest: u64) -> Result<(PathBuf, TreePath)> {
        let path = self.verified_path(latest)?;
        // A future product consumer still needs an explicit destination and
        // a last check before committing navigation or selecting the leaf.
        Ok((
            path.parent()
                .context("Missing generated parent")?
                .to_owned(),
            self.target.path.clone(),
        ))
    }

    fn prepare_preview(&self, latest: u64) -> Result<Document> {
        let path = self.verified_path(latest)?;
        // Confirm the same file on the opened read-only handle, not merely
        // on a path stat that could race a replacement.
        read_matching(&path, 1, 0, Some(&self.target.identity))
    }

    fn publish_preview(&self, latest: u64, preview: Document) -> Result<Document> {
        self.verified_path(latest)?;
        preview.validate()?;
        Ok(preview)
    }
}

pub(super) fn run_sample(f: &Fixture, files: usize) -> Result<()> {
    let root = f.root(1)?;
    let scope = f.read_subtree(root, "", &AtomicBool::new(false))?;
    let sample = if files > 2 {
        "exact:資料-000002.txt"
    } else {
        "exact:資料-000000.txt"
    };
    let event = search(scope.clone(), sample, false)?;
    let selection = Selection::from_row(scope, &event, 0)?;
    let (parent, relative) = selection.propose_reveal(3)?;
    ensure!(
        parent == root.path.join("sub") && relative.name().is_some(),
        "Generated reveal resolved outside the matching parent"
    );
    selection.publish_preview(3, selection.prepare_preview(3)?)?;
    println!(
        "Generated unopened-root selection and preview verified (no navigation or external open)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_named_unopened_root_hit_never_rebinds_to_another_catalog() -> Result<()> {
        let f = Fixture::new()?;
        f.seed(12)?;
        let left = f.root(0)?;
        let right = f.root(1)?;
        let stop = AtomicBool::new(false);
        let name = "sub/資料-000008.txt";
        std::fs::write(left.path.join(name), "left generated file")?;
        std::fs::write(right.path.join(name), "right generated file")?;
        for root in [left, right] {
            f.rebuild(root, &stop, || Ok(()))?;
        }
        let a = f.read_subtree(left, "", &stop)?;
        let b = f.read_subtree(right, "", &stop)?;
        let results = search_scopes(
            vec![a.clone(), b.clone()],
            "workspace: exact:資料-000008.txt",
        )?;
        let GuiEvent::PickerResults {
            results: rows,
            request_id,
            ..
        } = &results
        else {
            bail!("Missing generated scope result");
        };
        assert_eq!(rows.len(), 2);
        let i = rows
            .iter()
            .position(|hit| Arc::ptr_eq(&hit.target.root, &b.root))
            .context("Expected right generated candidate")?;
        assert!(Selection::from_row(a, &results, i).is_err());
        let approved = Selection::from_row(b, &results, i)?;
        let (parent, leaf) = approved.propose_reveal(*request_id)?;
        assert_eq!(leaf.to_string(), name);
        assert_eq!(parent, right.path.join("sub"));
        let doc = approved.prepare_preview(*request_id)?;
        let preview = approved.publish_preview(*request_id, doc)?;
        assert_eq!(std::str::from_utf8(&preview.data)?, "right generated file");
        assert!(approved.propose_reveal(request_id + 1).is_err());

        let in_flight = approved.prepare_preview(*request_id)?;
        // Loss/overflow invalidates even an unchanged file whose read ended
        // before the change. A caller cannot carry that preview into a new epoch.
        right.changed();
        assert!(approved.publish_preview(*request_id, in_flight).is_err());
        assert!(approved.propose_reveal(*request_id).is_err());
        Ok(())
    }

    #[test]
    fn unopened_root_does_not_preview_or_reveal_a_file_replaced_without_an_event() -> Result<()> {
        let f = Fixture::new()?;
        f.seed(12)?;
        let root = f.root(0)?;
        let stop = AtomicBool::new(false);
        let name = "sub/資料-000008.txt";
        f.rebuild(root, &stop, || Ok(()))?;
        let source = f.read_subtree(root, "", &stop)?;
        let event = search(source.clone(), "exact:資料-000008.txt", false)?;
        let selection = Selection::from_row(source, &event, 0)?;
        // Keep the original inode alive so this cannot accidentally pass
        // from inode reuse in a generated Linux tree.
        std::fs::rename(root.path.join(name), root.path.join("sub/parked.txt"))?;
        std::fs::write(root.path.join(name), b"replacement")?;
        assert!(selection.prepare_preview(3).is_err());
        assert!(selection.propose_reveal(3).is_err());
        Ok(())
    }
}
