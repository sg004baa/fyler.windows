//! The narrower filesystem-only fallback can be reviewed even on a platform
//! whose Shell is not yet known to honor the proposed default verb.
#[cfg(any(windows, test))]
use super::Registry;
use super::{Slot, Value};
use anyhow::{Context, ensure};
use std::path::Path;

const VERB: &str = "fyler.folder.93358674";
const SHELL: [&str; 2] = [
    r"Software\Classes\Directory\shell",
    r"Software\Classes\Drive\shell",
];

#[cfg(any(test, windows))]
struct Entry {
    slot: Slot,
    before: Option<Value>,
    after: Value,
}

#[cfg(any(test, windows))]
struct Plan {
    entries: Vec<Entry>,
}

const COM_VERB: &str = "fyler.folder.com.93358674";

fn clsid() -> &'static str {
    #[cfg(windows)]
    {
        fyler_fsops::explorer_com::CLSID_TEXT
    }
    #[cfg(not(windows))]
    {
        "{912227AE-5E13-4FDE-94F4-7171FA204104}"
    }
}

fn class_key(key: &str) -> String {
    format!(r"Software\Classes\CLSID\{}\{key}", clsid())
}

pub(super) fn is_default(slot: &Slot) -> bool {
    slot.name.is_empty() && SHELL.contains(&slot.key.as_str())
}

pub(super) fn slots(com: bool) -> Vec<Slot> {
    let verb = if com { COM_VERB } else { VERB };
    let mut result = Vec::new();
    if com {
        result.push(Slot {
            key: class_key("LocalServer32"),
            name: "",
        });
    }
    for root in SHELL {
        let own = format!(r"{root}\{verb}");
        let command = format!(r"{own}\command");
        result.push(Slot {
            key: own,
            name: "MUIVerb",
        });
        result.push(Slot {
            key: command.clone(),
            name: "",
        });
        if com {
            result.push(Slot {
                key: command,
                name: "DelegateExecute",
            });
        }
        result.push(Slot {
            key: root.into(),
            name: "",
        });
    }
    result
}

pub(super) fn competing_callbacks(com: bool) -> Vec<Slot> {
    let verb = if com { COM_VERB } else { VERB };
    let mut result = Vec::new();
    if com {
        result.extend([
            Slot {
                key: class_key("LocalServer32"),
                name: "ServerExecutable",
            },
            Slot {
                key: class_key("InprocServer32"),
                name: "",
            },
            Slot {
                key: class_key("TreatAs"),
                name: "",
            },
            Slot {
                key: class_key("AutoTreatAs"),
                name: "",
            },
        ]);
    }
    for root in SHELL {
        let own = format!(r"{root}\{verb}");
        result.extend([
            Slot {
                key: own.clone(),
                name: "ExplorerCommandHandler",
            },
            Slot {
                key: format!(r"{own}\DropTarget"),
                name: "CLSID",
            },
            Slot {
                key: format!(r"{own}\ddeexec"),
                name: "",
            },
        ]);
        if !com {
            result.push(Slot {
                key: format!(r"{own}\command"),
                name: "DelegateExecute",
            });
        }
    }
    result
}

pub(super) fn values(exe: &Path, com: bool) -> anyhow::Result<Vec<Value>> {
    let exe = exe.to_str().context("Unrepresentable executable path")?;
    ensure!(!exe.contains('"'), "Invalid executable path");
    let verb = if com { COM_VERB } else { VERB };
    let mut values = Vec::new();
    if com {
        values.push(Value::string(&format!(r#""{exe}" --internal-folder-com"#)));
    }
    for _ in SHELL {
        values.push(Value::string("Open folder in fyler"));
        values.push(Value::string(&format!(
            r#""{exe}" --internal-shell-open "%1\.""#
        )));
        if com {
            values.push(Value::string(clsid()));
        }
        values.push(Value::string(verb));
    }
    Ok(values)
}

pub(super) fn owner_path(command: &str) -> anyhow::Result<&str> {
    command
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix(r#"" --internal-shell-open "%1\.""#))
        .context("Invalid folder handler owner")
}

#[cfg(any(test, windows))]
impl Plan {
    fn prepare(registry: &impl Registry, exe: &Path, com: bool) -> anyhow::Result<Self> {
        let mut entries = Vec::with_capacity(6);
        for (slot, after) in slots(com).into_iter().zip(values(exe, com)?) {
            let before = registry.read(&slot)?;
            entries.push(Entry {
                slot,
                before,
                after,
            });
        }
        Ok(Self { entries })
    }

    fn report(&self) -> Vec<String> {
        let mut report = vec![
            "Folder-handler preview only; no registry changes made.".into(),
            "Current user only; ordinary filesystem folders and drives, not virtual Shell items or Win+E.".into(),
        ];
        for entry in &self.entries {
            let status = match &entry.before {
                Some(before) if before == &entry.after => "already matches",
                Some(_) => "existing typed value would be backed up",
                None => "value not present",
            };
            report.push(format!(
                "HKCU\\{} [{}]: {status}",
                entry.slot.key,
                if entry.slot.name.is_empty() {
                    "default"
                } else {
                    entry.slot.name
                }
            ));
        }
        report
    }

    #[cfg(test)]
    fn reversed(&self) -> impl Iterator<Item = (&Slot, &Value, Option<&Value>)> {
        self.entries
            .iter()
            .rev()
            .map(|v| (&v.slot, &v.after, v.before.as_ref()))
    }
}

#[cfg(any(test, windows))]
pub(super) fn preview(
    registry: &impl Registry,
    exe: &Path,
    com: bool,
) -> anyhow::Result<Vec<String>> {
    Ok(Plan::prepare(registry, exe, com)?.report())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explorer_registration::tests::TestRegistry;

    #[test]
    fn folder_preview_is_separate_from_context_menu_and_reverses_default_first() {
        let mut registry = TestRegistry::default();
        let existing = Value {
            kind: 3,
            bytes: vec![1, 7, 0],
        };
        let selected = Slot {
            key: SHELL[0].into(),
            name: "",
        };
        assert!(registry.replace(&selected, None, Some(&existing)).unwrap());
        let plan = Plan::prepare(&registry, Path::new("fyler.exe"), false).unwrap();
        assert_eq!(registry.read(&selected).unwrap(), Some(existing.clone()));
        assert_eq!(plan.entries.len(), 6);
        assert!(
            preview(&registry, Path::new("fyler.exe"), false).unwrap()[0]
                .contains("no registry changes")
        );
        assert!(
            plan.entries
                .iter()
                .all(|row| !row.slot.key.contains("fyler.open")
                    && !row.slot.key.contains(r"Classes\Folder\")
                    && !row.slot.key.contains(r"\shell\open"))
        );
        let reverse: Vec<_> = plan.reversed().collect();
        assert_eq!(reverse[0].0.key, SHELL[1]);
        assert_eq!(reverse[3].0.key, SHELL[0]);
        assert_eq!(reverse[3].2, Some(&existing));
        assert!(Plan::prepare(&registry, Path::new("bad\"exe"), false).is_err());
    }
}
