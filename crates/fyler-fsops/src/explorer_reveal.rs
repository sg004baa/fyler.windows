//! Explorer-owned selection, not invocation of the currently associated verb.
use anyhow::{Context, ensure};
use std::{
    collections::BTreeMap,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::Win32::UI::Shell::{
    Common::ITEMIDLIST, ILFindLastID, ILFree, ILIsParent, SHOpenFolderAndSelectItems,
    SHParseDisplayName,
};
use windows::core::PCWSTR;

struct Pidl(*mut ITEMIDLIST);

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { ILFree(Some(self.0)) }
    }
}

fn pidl(path: &Path) -> anyhow::Result<Pidl> {
    let units = path.as_os_str().encode_wide().collect::<Vec<_>>();
    ensure!(!units.contains(&0), "NUL in Explorer path");
    let wide = units.into_iter().chain([0]).collect::<Vec<_>>();
    let mut result = std::ptr::null_mut();
    unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut result, 0, None) }?;
    ensure!(
        !result.is_null(),
        "Explorer did not resolve the selected path"
    );
    Ok(Pidl(result))
}

/// Show the same ordinary items in Explorer; drives/roots without a parent
/// are selected individually. The caller has already validated the namespace.
pub fn selected(paths: &[PathBuf]) -> anyhow::Result<()> {
    let _apartment = crate::openwith::ComApartment::initialize()?;
    let mut grouped = BTreeMap::<Option<&Path>, Vec<&Path>>::new();
    for path in paths {
        grouped.entry(path.parent()).or_default().push(path);
    }
    let mut errors = Vec::new();
    for (parent, items) in grouped {
        let attempt = |parent: Option<&Path>, items: &[&Path]| -> anyhow::Result<()> {
            let selected = items
                .iter()
                .map(|path| pidl(path))
                .collect::<anyhow::Result<Vec<_>>>()?;
            if let Some(parent) = parent {
                let folder = pidl(parent)?;
                let mut ids = Vec::with_capacity(selected.len());
                for item in &selected {
                    // The last component is valid only as an actual immediate
                    // child of this exact Shell folder, not merely a path match.
                    ensure!(
                        unsafe { ILIsParent(folder.0, item.0, true) }.as_bool(),
                        "Explorer item has a different parent"
                    );
                    ids.push(unsafe { ILFindLastID(item.0) }.cast_const());
                }
                unsafe { SHOpenFolderAndSelectItems(folder.0, Some(&ids), 0) }?;
            } else {
                for item in selected {
                    unsafe { SHOpenFolderAndSelectItems(item.0, None, 0) }?;
                }
            }
            Ok(())
        };
        if let Err(error) =
            attempt(parent, &items).context("Could not show the requested items in Explorer")
        {
            errors.push(format!("{error:#}"));
        }
    }
    ensure!(errors.is_empty(), "{}", errors.join("; "));
    Ok(())
}

/// Use the exact opaque selection from the authenticated COM invoker.
pub(crate) fn shell_item(item: &windows::Win32::UI::Shell::IShellItem) -> anyhow::Result<()> {
    let item = unsafe { windows::Win32::UI::Shell::SHGetIDListFromObject(item) }?;
    ensure!(!item.is_null(), "Shell selection has no ID");
    let id = Pidl(item);
    unsafe { SHOpenFolderAndSelectItems(id.0, None, 0) }?;
    Ok(())
}
