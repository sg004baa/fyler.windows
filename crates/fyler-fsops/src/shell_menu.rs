//! Query and invoke Shell extension actions in the isolated Shell process.

use std::path::PathBuf;

use fyler_core::shell_menu::ShellMenuEntry;

#[cfg(windows)]
pub fn list(paths: &[PathBuf], background: bool) -> anyhow::Result<Vec<ShellMenuEntry>> {
    windows_menu::with_actions(paths, background, |_, actions| {
        Ok(actions.into_iter().map(|action| action.entry).collect())
    })
}

#[cfg(windows)]
pub fn invoke(paths: &[PathBuf], background: bool, verb: &str, label: &str) -> anyhow::Result<()> {
    windows_menu::invoke(paths, background, verb, label)
}

#[cfg(not(windows))]
pub fn list(_paths: &[PathBuf], _background: bool) -> anyhow::Result<Vec<ShellMenuEntry>> {
    Ok(Vec::new())
}

#[cfg(not(windows))]
pub fn invoke(
    _paths: &[PathBuf],
    _background: bool,
    _verb: &str,
    _label: &str,
) -> anyhow::Result<()> {
    anyhow::bail!("Windows Shell actions are unavailable on this platform")
}

/// Same filtered Shell verbs as the ordinary pane context menu.
#[cfg(windows)]
pub fn supports_external(verb: &str) -> bool {
    external_verb(verb)
}

/// The standard actions are represented by the existing fyler actions. The
/// Shell cannot invoke them from this menu, where approval and jobs are absent.
#[cfg(any(windows, test))]
fn external_verb(verb: &str) -> bool {
    if verb.is_empty() || !verb.chars().all(|ch| ch.is_ascii_graphic()) {
        return false;
    }
    let normalized = verb.to_ascii_lowercase();
    let components = normalized.split(|ch: char| !ch.is_ascii_alphanumeric());
    !components.into_iter().any(|word| {
        matches!(
            word,
            "7zip"
                | "archive"
                | "compress"
                | "copy"
                | "copyaspath"
                | "create"
                | "cut"
                | "delete"
                | "disconnect"
                | "eject"
                | "format"
                | "mount"
                | "unmount"
                | "erase"
                | "extract"
                | "fyler"
                | "link"
                | "move"
                | "new"
                | "open"
                | "openas"
                | "openwith"
                | "paste"
                | "pastelink"
                | "permanentdelete"
                | "properties"
                | "remove"
                | "rename"
                | "renamefolder"
                | "runas"
                | "shortcut"
                | "undo"
                | "unzip"
                | "zip"
        )
    })
}

#[cfg(windows)]
mod windows_menu {
    use std::mem::size_of;
    use std::path::PathBuf;

    use anyhow::{Context, ensure};
    use fyler_core::shell_menu::ShellMenuEntry;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Shell::{
        CMF_NORMAL, CMF_SYNCCASCADEMENU, CMINVOKECOMMANDINFO, GCS_VERBW, IContextMenu,
        IContextMenu2, IContextMenu3, IShellFolder, SEE_MASK_NOASYNC, SHBindToParent,
    };
    use windows::Win32::UI::Shell::{ILFindLastID, SHGetDesktopFolder};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, DestroyMenu, GetMenuItemCount, GetMenuItemInfoW, HMENU, MENUITEMINFOW,
        MFS_DISABLED, MFT_OWNERDRAW, MFT_SEPARATOR, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_STRING,
        MIIM_SUBMENU, SW_SHOWNORMAL, WM_INITMENUPOPUP,
    };
    use windows::core::{Interface, PCSTR, PSTR, PWSTR};

    use crate::openwith::{Apartment, ItemId};

    const FIRST_COMMAND: u32 = 1;
    const LAST_COMMAND: u32 = 0x7fff;
    const MAX_DEPTH: usize = 4;
    const MAX_ACTIONS: usize = 64;

    struct Popup(HMENU);

    impl Drop for Popup {
        fn drop(&mut self) {
            let _ = unsafe { DestroyMenu(self.0) };
        }
    }

    pub(super) struct Action {
        pub(super) entry: ShellMenuEntry,
        id: u32,
    }

    pub(super) fn with_actions<T>(
        paths: &[PathBuf],
        background: bool,
        callback: impl FnOnce(&IContextMenu, Vec<Action>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let first = paths.first().context("Empty Windows Shell selection")?;
        let _apartment = Apartment::new()?;
        let ids = paths
            .iter()
            .map(|path| ItemId::parse(path))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let menu: IContextMenu = if background {
            ensure!(ids.len() == 1, "A background menu requires one folder");
            let desktop = unsafe { SHGetDesktopFolder() }?;
            let folder: IShellFolder = unsafe { desktop.BindToObject(ids[0].0, None) }?;
            unsafe { folder.CreateViewObject(HWND::default()) }?
        } else {
            ensure!(
                paths.iter().all(|path| path.parent() == first.parent()),
                "Windows Shell actions for this selection require a common parent"
            );
            let parent: IShellFolder = unsafe { SHBindToParent(ids[0].0, None) }?;
            let children = ids
                .iter()
                .map(|id| unsafe { ILFindLastID(id.0) }.cast_const())
                .collect::<Vec<_>>();
            ensure!(
                children.iter().all(|child| !child.is_null()),
                "Windows Shell did not identify all selected items"
            );
            // Child pointers refer to the PIDLs that are owned by ids.
            unsafe { parent.GetUIObjectOf(HWND::default(), &children, None) }?
        };
        let popup = Popup(unsafe { CreatePopupMenu() }?);
        unsafe {
            menu.QueryContextMenu(
                popup.0,
                0,
                FIRST_COMMAND,
                LAST_COMMAND,
                CMF_NORMAL | CMF_SYNCCASCADEMENU,
            )
        }
        .ok()?;
        let mut actions = Vec::new();
        collect(&menu, popup.0, "", 0, true, &mut actions);
        callback(&menu, actions)
    }

    pub(super) fn invoke(
        paths: &[PathBuf],
        background: bool,
        verb: &str,
        label: &str,
    ) -> anyhow::Result<()> {
        ensure!(
            super::external_verb(verb),
            "This action must use fyler's operation flow"
        );
        with_actions(paths, background, |menu, actions| {
            let mut matches = actions.iter().filter(|action| {
                action.entry.enabled && action.entry.verb == verb && action.entry.label == label
            });
            let item = matches
                .next()
                .context("The Windows Shell action has changed or is unavailable")?;
            ensure!(
                matches.next().is_none(),
                "Windows Shell returned an ambiguous action"
            );
            let info = CMINVOKECOMMANDINFO {
                cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
                fMask: SEE_MASK_NOASYNC,
                // COM accepts a command offset as a low-word integer resource.
                lpVerb: PCSTR((item.id - FIRST_COMMAND) as usize as *const u8),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            unsafe { menu.InvokeCommand(&info) }?;
            Ok(())
        })
    }

    fn collect(
        context: &IContextMenu,
        menu: HMENU,
        prefix: &str,
        depth: usize,
        parent_enabled: bool,
        actions: &mut Vec<Action>,
    ) {
        for position in 0..unsafe { GetMenuItemCount(Some(menu)) }.clamp(0, 256) as u32 {
            if actions.len() >= MAX_ACTIONS {
                break;
            }
            let mut text = [0u16; 256];
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_STATE | MIIM_STRING | MIIM_SUBMENU | MIIM_FTYPE,
                dwTypeData: PWSTR(text.as_mut_ptr()),
                cch: text.len() as u32,
                ..Default::default()
            };
            if unsafe { GetMenuItemInfoW(menu, position, true, &mut item) }.is_err()
                || item.fType.contains(MFT_SEPARATOR)
                || item.fType.contains(MFT_OWNERDRAW)
            {
                continue;
            }
            let label = String::from_utf16_lossy(&text[..(item.cch as usize).min(text.len() - 1)]);
            let label = label
                .split('\t')
                .next()
                .unwrap_or_default()
                .replace("&&", "\u{1}")
                .replace('&', "")
                .replace('\u{1}', "&");
            if label.is_empty() {
                continue;
            }
            let label = format!("{prefix}{label}");
            let enabled = parent_enabled && item.fState.0 & MFS_DISABLED.0 == 0;
            if !item.hSubMenu.is_invalid() {
                if depth < MAX_DEPTH {
                    initialize_submenu(context, item.hSubMenu, position);
                    collect(
                        context,
                        item.hSubMenu,
                        &format!("{label} / "),
                        depth + 1,
                        enabled,
                        actions,
                    );
                }
                continue;
            }
            if !(FIRST_COMMAND..=LAST_COMMAND).contains(&item.wID) {
                continue;
            }
            let Some(verb) = canonical_verb(context, item.wID) else {
                continue;
            };
            if super::external_verb(&verb) {
                actions.push(Action {
                    entry: ShellMenuEntry {
                        label,
                        verb,
                        enabled,
                    },
                    id: item.wID,
                });
            }
        }
    }

    fn initialize_submenu(context: &IContextMenu, menu: HMENU, position: u32) {
        let menu = WPARAM(menu.0 as usize);
        let position = LPARAM(position as isize);
        if let Ok(menu3) = context.cast::<IContextMenu3>()
            && unsafe { menu3.HandleMenuMsg2(WM_INITMENUPOPUP, menu, position, None) }.is_ok()
        {
            return;
        }
        if let Ok(menu2) = context.cast::<IContextMenu2>() {
            let _ = unsafe { menu2.HandleMenuMsg(WM_INITMENUPOPUP, menu, position) };
        }
    }

    fn canonical_verb(context: &IContextMenu, id: u32) -> Option<String> {
        let mut name = [0u16; 128];
        // GCS_VERBW requires a UTF-16 buffer despite the API's PSTR parameter.
        unsafe {
            context.GetCommandString(
                (id - FIRST_COMMAND) as usize,
                GCS_VERBW,
                None,
                PSTR(name.as_mut_ptr().cast()),
                name.len() as u32,
            )
        }
        .ok()?;
        let end = name.iter().position(|&unit| unit == 0)?;
        String::from_utf16(&name[..end]).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::external_verb;

    #[test]
    fn native_menu_cannot_invoke_known_managed_actions() {
        for verb in [
            "delete",
            "Windows.Copy",
            "rename",
            "openwith",
            "fyler.open.93358674",
            "zip",
            "",
        ] {
            assert!(!external_verb(verb), "{verb}");
        }
        assert!(external_verb("share"));
        assert!(external_verb("vendor.view-metadata"));
    }
}
