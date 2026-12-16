//! The narrower filesystem-only fallback can be reviewed even on a platform
//! whose Shell is not yet known to honor the proposed default verb.
use super::{Registry, Slot, Value};
use anyhow::{Context, ensure};
use std::path::Path;

const VERB: &str = "fyler.folder.93358674";
const SHELL: [&str; 2] = [
    r"Software\Classes\Directory\shell",
    r"Software\Classes\Drive\shell",
];

struct Entry {
    slot: Slot,
    before: Option<Value>,
    after: Value,
}

struct Plan {
    entries: Vec<Entry>,
}

impl Plan {
    fn prepare(registry: &impl Registry, exe: &Path) -> anyhow::Result<Self> {
        let exe = exe.to_str().context("Unrepresentable executable path")?;
        ensure!(!exe.contains('"'), "Invalid executable path");
        let mut entries = Vec::with_capacity(6);
        let mut observe = |key: String, name, after| {
            let slot = Slot { key, name };
            let before = registry.read(&slot)?;
            entries.push(Entry {
                slot,
                before,
                after,
            });
            anyhow::Ok(())
        };
        for root in SHELL {
            // Create a named verb before pointing the default to it. Restoring
            // the plan goes in reverse order; the optional context-menu verb
            // is not shared with this fallback or Win+E.
            let own = format!(r"{root}\{VERB}");
            observe(
                own.clone(),
                "MUIVerb",
                Value::string("Open folder in fyler"),
            )?;
            observe(
                format!(r"{own}\command"),
                "",
                Value::string(&format!(r#""{exe}" "%1\.""#)),
            )?;
            observe(root.into(), "", Value::string(VERB))?;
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

pub(super) fn preview(registry: &impl Registry, exe: &Path) -> anyhow::Result<Vec<String>> {
    Ok(Plan::prepare(registry, exe)?.report())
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
        let plan = Plan::prepare(&registry, Path::new("fyler.exe")).unwrap();
        assert_eq!(registry.read(&selected).unwrap(), Some(existing.clone()));
        assert_eq!(plan.entries.len(), 6);
        assert!(
            preview(&registry, Path::new("fyler.exe")).unwrap()[0].contains("no registry changes")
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
        assert!(Plan::prepare(&registry, Path::new("bad\"exe")).is_err());
    }
}
