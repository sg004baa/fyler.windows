//! Reversible per-user registration for the Explorer command-line verb.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

mod folder_default;

#[cfg(windows)]
fn print_folder_preview(com: bool) -> anyhow::Result<()> {
    for line in folder_default::preview(&ExplorerRegistry, &std::env::current_exe()?, com)? {
        println!("{line}");
    }
    Ok(())
}

pub(crate) const REGISTER: &str = "--register-explorer";
pub(crate) const RESTORE: &str = "--restore-explorer";
pub(crate) const STATUS: &str = "--explorer-status";
const UNINSTALL: &str = "--restore-explorer-for-uninstall";

const SCOPES: [(&str, &str); 3] = [
    (
        r"Software\Classes\Directory\shell\fyler.open.93358674",
        "%1",
    ),
    (
        r"Software\Classes\Directory\Background\shell\fyler.open.93358674",
        "%V",
    ),
    (r"Software\Classes\Drive\shell\fyler.open.93358674", "%1"),
];
const ACTIVE: &str = "Active (Explorer context-menu verb)";
const VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Value {
    kind: u32,
    bytes: Vec<u8>,
}

impl Value {
    fn string(text: &str) -> Self {
        Self {
            kind: 1, // REG_SZ
            bytes: text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect(),
        }
    }
}

#[derive(Clone, Debug)]
struct Slot {
    key: String,
    name: &'static str,
}

fn slots() -> impl Iterator<Item = Slot> {
    SCOPES.into_iter().flat_map(|(key, _)| {
        [
            Slot {
                key: key.into(),
                name: "MUIVerb",
            },
            Slot {
                key: key.into(),
                name: "Icon",
            },
            Slot {
                key: format!(r"{key}\command"),
                name: "",
            },
        ]
    })
}

fn registration(exe: &Path) -> anyhow::Result<Vec<Value>> {
    let exe = exe
        .to_str()
        .context("The executable path cannot be represented for Explorer")?;
    ensure!(
        !exe.contains('"'),
        "Invalid executable path for Explorer registration"
    );
    Ok(SCOPES
        .into_iter()
        .flat_map(|(_, path)| {
            [
                Value::string("Open in fyler"),
                Value::string(exe),
                // The final component keeps a drive root's backslash from escaping the quote.
                Value::string(&format!(r#""{exe}" "{path}\.""#)),
            ]
        })
        .collect())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    before: Vec<Option<Value>>,
    applied: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retarget: Option<Vec<Value>>,
}

impl Record {
    fn still_owned(&self, index: usize, current: Option<&Value>) -> bool {
        current == Some(&self.applied[index])
            || self
                .retarget
                .as_ref()
                .is_some_and(|plan| current == Some(&plan[index]))
    }
}

type Changes<'a> = [(Slot, Option<&'a Value>, Option<&'a Value>)];

trait Registry {
    fn replace_batch(&mut self, changes: &Changes<'_>) -> anyhow::Result<bool>;
    fn read(&self, slot: &Slot) -> anyhow::Result<Option<Value>>;
    /// A mismatch performs no write. Implementations must keep the compare and
    /// write inside a single boundary; a separate second read cannot close the race.
    fn replace(
        &mut self,
        slot: &Slot,
        expected: Option<&Value>,
        value: Option<&Value>,
    ) -> anyhow::Result<bool>;
}

#[cfg(windows)]
struct ExplorerRegistry;

#[cfg(windows)]
impl Registry for ExplorerRegistry {
    fn replace_batch(&mut self, changes: &Changes<'_>) -> anyhow::Result<bool> {
        use fyler_fsops::explorer_registry::Change;
        fyler_fsops::explorer_registry::compare_batch(
            &changes
                .iter()
                .map(|(slot, expected, value)| Change {
                    key: &slot.key,
                    name: slot.name,
                    expected: expected.map(|v| (v.kind, v.bytes.as_slice())),
                    value: value.map(|v| (v.kind, v.bytes.as_slice())),
                })
                .collect::<Vec<_>>(),
        )
    }

    fn read(&self, slot: &Slot) -> anyhow::Result<Option<Value>> {
        Ok(fyler_fsops::explorer_registry::read(&slot.key, slot.name)?
            .map(|(kind, bytes)| Value { kind, bytes }))
    }

    fn replace(
        &mut self,
        slot: &Slot,
        expected: Option<&Value>,
        value: Option<&Value>,
    ) -> anyhow::Result<bool> {
        fyler_fsops::explorer_registry::compare_replace(
            &slot.key,
            slot.name,
            expected.map(|v| (v.kind, v.bytes.as_slice())),
            value.map(|v| (v.kind, v.bytes.as_slice())),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Feature {
    ContextMenu,
    Logon,
    FolderTrial,
    FolderComTrial,
}

impl Feature {
    const fn is_trial(self) -> bool {
        matches!(self, Self::FolderTrial | Self::FolderComTrial)
    }
    const fn is_com(self) -> bool {
        matches!(self, Self::FolderComTrial)
    }
    const fn opposite_trial(self) -> Self {
        if self.is_com() {
            Self::FolderTrial
        } else {
            Self::FolderComTrial
        }
    }

    fn slots(self) -> Vec<Slot> {
        match self {
            Self::ContextMenu => slots().collect(),
            Self::FolderTrial | Self::FolderComTrial => folder_default::slots(self.is_com()),
            Self::Logon => vec![Slot {
                key: r"Software\Microsoft\Windows\CurrentVersion\Run".into(),
                name: "fyler.start-resident.93358674",
            }],
        }
    }

    fn values(self, exe: &Path) -> anyhow::Result<Vec<Value>> {
        match self {
            Self::ContextMenu => registration(exe),
            Self::FolderTrial | Self::FolderComTrial => folder_default::values(exe, self.is_com()),
            Self::Logon => {
                let exe = exe
                    .to_str()
                    .context("Unrepresentable logon executable path")?;
                ensure!(!exe.contains('"'), "Invalid logon executable path");
                let value = format!(r#""{exe}" --start-resident"#);
                ensure!(
                    value.encode_utf16().count() <= 260,
                    "Windows logon command exceeds 260 UTF-16 units"
                );
                Ok(vec![Value::string(&value)])
            }
        }
    }

    fn owner(self, values: &[Value]) -> anyhow::Result<PathBuf> {
        let item = match self {
            Self::ContextMenu | Self::FolderTrial => &values[1],
            Self::Logon | Self::FolderComTrial => &values[0],
        };
        let (chunks, tail) = item.bytes.as_chunks::<2>();
        ensure!(
            item.kind == 1 && tail.is_empty(),
            "Invalid registration owner"
        );
        let (last, units) = chunks.split_last().context("Invalid registration owner")?;
        ensure!(u16::from_le_bytes(*last) == 0, "Invalid registration owner");
        let units = units
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>();
        ensure!(!units.contains(&0), "Invalid registration owner");
        let command = String::from_utf16(&units)?;
        let path = match self {
            Self::ContextMenu => command.as_str(),
            Self::FolderTrial => folder_default::owner_path(&command)?,
            Self::FolderComTrial => command
                .strip_prefix('"')
                .and_then(|text| text.strip_suffix(r#"" --internal-folder-com"#))
                .context("Invalid folder COM registration owner")?,
            Self::Logon => command
                .strip_prefix('"')
                .and_then(|text| text.strip_suffix(r#"" --start-resident"#))
                .context("Invalid logon registration owner")?,
        };
        let path = PathBuf::from(path);
        ensure!(self.values(&path)? == values, "Invalid registration owner");
        Ok(path)
    }

    const fn file(self) -> &'static str {
        match self {
            Self::ContextMenu => "explorer-registration.json",
            Self::Logon => "logon-registration.json",
            Self::FolderTrial => "folder-trial-registration.json",
            Self::FolderComTrial => "folder-com-trial-registration.json",
        }
    }

    const fn active(self) -> &'static str {
        match self {
            Self::ContextMenu => ACTIVE,
            Self::Logon => "Active (logon startup; Windows policy still applies)",
            Self::FolderTrial => "CLI trial values present (Explorer behavior not verified)",
            Self::FolderComTrial => "COM trial values present (Explorer behavior not verified)",
        }
    }
}

fn publish_record(from: &Path, to: &Path, replace: bool) -> anyhow::Result<()> {
    #[cfg(windows)]
    return fyler_fsops::explorer_registry::publish_recovery_record(from, to, replace);
    #[cfg(not(windows))]
    {
        if replace {
            fs::rename(from, to)?;
        } else {
            fs::hard_link(from, to)?;
            fs::remove_file(from)?;
        }
        Ok(())
    }
}

struct Store {
    feature: Feature,
    path: PathBuf,
    _lock: fs::File,
}

impl Store {
    #[cfg(test)]
    fn open(directory: &Path) -> anyhow::Result<Self> {
        Self::open_feature(directory, Feature::ContextMenu)
    }

    fn open_feature(directory: &Path, feature: Feature) -> anyhow::Result<Self> {
        fs::create_dir_all(directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("registration.lock"))?;
        lock.try_lock()
            .context("Another fyler process is managing Explorer registration")?;
        Ok(Self {
            path: directory.join(feature.file()),
            feature,
            _lock: lock,
        })
    }

    fn load(&self) -> anyhow::Result<Option<Record>> {
        let file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut data = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 <= MAX_RECORD_BYTES,
            "Explorer recovery record is too large"
        );
        let record: Record =
            serde_json::from_slice(&data).context("Invalid Explorer recovery record")?;
        let count = self.feature.slots().len();
        ensure!(
            record.version == VERSION
                && record.before.len() == count
                && record.applied.len() == count
                && record
                    .retarget
                    .as_ref()
                    .is_none_or(|plan| plan.len() == count),
            "Unsupported Explorer recovery record"
        );
        Ok(Some(record))
    }

    fn record(&self, record: &Record) -> anyhow::Result<()> {
        self.save(record, false)
    }

    fn save(&self, record: &Record, replace: bool) -> anyhow::Result<()> {
        let data = serde_json::to_vec(record)?;
        ensure!(
            data.len() as u64 <= MAX_RECORD_BYTES,
            "Explorer recovery record is too large"
        );
        let temporary = self.path.with_extension(format!(
            "{}.pending",
            crate::undo_journal::new_transaction_id()
        ));
        let mut file = fs::File::create_new(&temporary)?;
        let staged = file.write_all(&data).and_then(|()| file.sync_all());
        drop(file);
        let result = staged
            .map_err(anyhow::Error::from)
            .and_then(|()| publish_record(&temporary, &self.path, replace));
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result.context("Save the recovery record without replacing earlier evidence before changing the registry")
    }

    fn enable(&self, registry: &mut impl Registry, applied: Vec<Value>) -> anyhow::Result<()> {
        if self.feature.is_trial() {
            ensure!(
                !self
                    .path
                    .with_file_name(self.feature.opposite_trial().file())
                    .try_exists()?,
                "Restore the other folder-handler trial before enabling this one"
            );
        }
        let record = match self.load()? {
            Some(record) => {
                ensure!(
                    record.applied == applied,
                    "Restore the previous Explorer registration before registering another executable"
                );
                ensure!(
                    record.retarget.is_none(),
                    "Finish or restore the pending registration move"
                );
                record
            }
            None => {
                let before: Vec<Option<Value>> = self
                    .feature
                    .slots()
                    .into_iter()
                    .map(|slot| registry.read(&slot))
                    .collect::<anyhow::Result<_>>()?;
                if self.feature == Feature::Logon {
                    ensure!(
                        before == [None],
                        "Existing logon entry belongs to another registration"
                    );
                }
                if self.feature.is_trial() {
                    ensure!(
                        self.feature
                            .slots()
                            .iter()
                            .zip(&before)
                            .all(
                                |(slot, value)| folder_default::is_default(slot) || value.is_none()
                            ),
                        "A folder trial verb with the same name is already present"
                    );
                }
                let record = Record {
                    version: VERSION,
                    before,
                    applied,
                    retarget: None,
                };
                self.record(&record)?;
                record
            }
        };
        if self.feature.is_trial() {
            return self.apply_folder_trial(registry, &record, false);
        }
        for (index, slot) in self.feature.slots().into_iter().enumerate() {
            let current = registry.read(&slot)?;
            let target = Some(&record.applied[index]);
            ensure!(
                current.as_ref() == target || current == record.before[index],
                "Explorer registry value changed outside fyler: {} ({})",
                slot.key,
                slot.name
            );
            if current.as_ref() != target {
                ensure!(
                    registry.replace(&slot, current.as_ref(), target)?,
                    "Explorer registry value changed during registration: {} ({})",
                    slot.key,
                    slot.name
                );
            }
        }
        Ok(())
    }

    fn restore(&self, registry: &mut impl Registry) -> anyhow::Result<()> {
        let Some(record) = self.load()? else {
            return Ok(());
        };
        if record.retarget.is_some() {
            self.restore_versions(registry, &record, false)?;
            fs::remove_file(&self.path)?;
            return Ok(());
        }
        if self.feature.is_trial() {
            self.apply_folder_trial(registry, &record, true)?;
            fs::remove_file(&self.path)?;
            return Ok(());
        }
        let mut conflicts = Vec::new();
        // Withdraw each command before restoring the corresponding presentation values.
        for (index, slot) in self.feature.slots().into_iter().enumerate().rev() {
            let current = registry.read(&slot)?;
            if current == record.before[index] {
                continue;
            }
            let ours = Some(&record.applied[index]);
            if current.as_ref() != ours
                || !registry.replace(&slot, ours, record.before[index].as_ref())?
            {
                conflicts.push(format!("{} ({})", slot.key, slot.name));
            }
        }
        ensure!(
            conflicts.is_empty(),
            "Explorer registry values changed outside fyler: {}",
            conflicts.join(", ")
        );
        fs::remove_file(&self.path)?;
        Ok(())
    }

    fn release_conflict(&self, registry: &mut impl Registry) -> anyhow::Result<()> {
        let Some(record) = self.load()? else {
            return Ok(());
        };
        // This explicit operation differs from Restore: a value taken by
        // another application is intentionally left in place. Preserve the
        // original typed record under a new name before applying anything.
        let history = self.path.with_extension(format!(
            "{}.retained.json",
            crate::undo_journal::new_transaction_id()
        ));
        let bytes = serde_json::to_vec(&record)?;
        let mut file = fs::File::create_new(&history)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);

        self.restore_versions(registry, &record, true)?;
        fs::remove_file(&self.path)?;
        Ok(())
    }

    // A staged move keeps both valid generation values and the original
    // recovery baseline in the same journal. Reject torn/mismatched live
    // state rather than guessing which generation was applied.
    fn restore_versions(
        &self,
        registry: &mut impl Registry,
        record: &Record,
        release: bool,
    ) -> anyhow::Result<()> {
        let slots = self.feature.slots();
        let read = slots
            .iter()
            .map(|slot| registry.read(slot))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut changes = Vec::with_capacity(slots.len());
        for (i, slot) in slots.into_iter().enumerate() {
            let current = read[i].as_ref();
            let original = record.before[i].as_ref();
            let owned = record.still_owned(i, current);
            ensure!(
                release || current == original || owned,
                "Registration conflicts with an outside change"
            );
            changes.push((slot, current, if owned { original } else { current }));
        }
        ensure!(
            registry.replace_batch(&changes)?,
            "Registry changed during recovery"
        );
        Ok(())
    }

    #[cfg(any(test, windows))]
    fn retarget(
        &self,
        registry: &mut impl Registry,
        previous: &Path,
        current: &Path,
    ) -> anyhow::Result<()> {
        let Some(mut record) = self.load()? else {
            return Ok(());
        };
        if record.applied != self.feature.values(previous)? {
            // The supplied previous installation did not own this feature.
            ensure!(
                record.retarget.is_none(),
                "Another registration move is pending"
            );
            return Ok(());
        }
        let desired = self.feature.values(current)?;
        if record.applied == desired {
            return Ok(());
        }
        let slots = self.feature.slots();
        let live = slots
            .iter()
            .map(|slot| registry.read(slot))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let all_match = |values: &[Value]| {
            live.iter()
                .zip(values)
                .all(|(current, expected)| current.as_ref() == Some(expected))
        };
        let already_staged = record.retarget.as_ref() == Some(&desired);
        ensure!(
            record.retarget.is_none() || already_staged,
            "Restore or resume the original pending move first"
        );
        ensure!(
            all_match(&record.applied) || already_staged && all_match(&desired),
            "Integration changed outside fyler; it was not moved"
        );
        if !already_staged {
            record.retarget = Some(desired.clone());
            self.save(&record, true)?;
        }
        let mut changes = slots
            .into_iter()
            .enumerate()
            .map(|(i, slot)| (slot, live[i].as_ref(), Some(&desired[i])))
            .collect::<Vec<_>>();
        if self.feature.is_trial() {
            changes.extend(
                folder_default::competing_callbacks(self.feature.is_com())
                    .into_iter()
                    .map(|slot| (slot, None, None)),
            );
        }
        ensure!(
            registry.replace_batch(&changes)?,
            "Integration changed during its move; recovery record preserved"
        );
        record.applied = desired;
        record.retarget = None;
        self.save(&record, true)
    }

    fn apply_folder_trial(
        &self,
        registry: &mut impl Registry,
        record: &Record,
        restoring: bool,
    ) -> anyhow::Result<()> {
        // The default pointer and its command must change together. In a
        // conflict neither branch may dismantle a different live handler.
        let all = self.feature.slots();
        let currents = all
            .iter()
            .map(|slot| registry.read(slot))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut changes = Vec::with_capacity(all.len() + 8);
        for (i, slot) in all.into_iter().enumerate() {
            let current = currents[i].as_ref();
            let old = record.before[i].as_ref();
            let owned = Some(&record.applied[i]);
            ensure!(
                current == old || current == owned,
                "Folder handler value changed outside fyler: {} ({})",
                slot.key,
                slot.name
            );
            changes.push((slot, current, if restoring { old } else { owned }));
        }
        if !restoring {
            // A same-name extension accepting a different Shell callback
            // must never be promoted as the new default.
            for slot in folder_default::competing_callbacks(self.feature.is_com()) {
                changes.push((slot, None, None));
            }
        }
        ensure!(
            registry.replace_batch(&changes)?,
            "Folder handler changed while being applied"
        );
        Ok(())
    }

    fn restore_from_uninstaller(
        &self,
        registry: &mut impl Registry,
        current: &Path,
        same_file: impl FnOnce(&Path, &Path) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        let Some(record) = self.load()? else {
            return Ok(true);
        };
        let desired = self.feature.values(current)?;
        if record.applied != desired && record.retarget.as_ref() != Some(&desired) {
            let stored = self.feature.owner(&record.applied)?;
            if !same_file(&stored, current)? {
                return Ok(false);
            }
        }
        self.restore(registry)?;
        Ok(true)
    }

    fn status(&self, registry: &impl Registry) -> anyhow::Result<&'static str> {
        let Some(record) = self.load()? else {
            return Ok("Disabled");
        };
        if record.retarget.is_some() {
            return Ok("Retarget pending; restore or resume the same move");
        }
        let mut installed = true;
        for (index, slot) in self.feature.slots().into_iter().enumerate() {
            let current = registry.read(&slot)?;
            if current.as_ref() == Some(&record.applied[index]) {
                continue;
            }
            if current != record.before[index] {
                return Ok("Conflict");
            }
            installed = false;
        }
        Ok(if installed {
            self.feature.active()
        } else {
            "Recovery pending"
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Inspect,
    Register,
    Restore,
    Uninstall,
    LogonInspect,
    LogonRegister,
    LogonRestore,
    FolderInspect,
    FolderEnable,
    FolderRestore,
    FolderComInspect,
    FolderComEnable,
    FolderComRestore,
    ReleaseContext,
    ReleaseLogon,
    ReleaseFolder,
    ReleaseFolderCom,
}

#[cfg(windows)]
pub(crate) fn retarget_from(previous: &Path) -> anyhow::Result<()> {
    ensure!(
        cfg!(target_env = "msvc") && !fyler_fsops::privilege::is_elevated()?,
        "Registration move requires the standard-user Windows MSVC release"
    );
    ensure!(
        previous.is_absolute(),
        "Previous installed executable must be an absolute path"
    );
    let current = std::env::current_exe()?;
    let directory = fyler_fsops::known_folders::local_app_data()
        .context("Local AppData is unavailable")?
        .join("fyler")
        .join("explorer-integration");
    if !directory.try_exists()? {
        return Ok(());
    }
    let mut registry = ExplorerRegistry;
    let result = (|| {
        for feature in [
            Feature::FolderComTrial,
            Feature::FolderTrial,
            Feature::Logon,
            Feature::ContextMenu,
        ] {
            Store::open_feature(&directory, feature)?.retarget(
                &mut registry,
                previous,
                &current,
            )?;
        }
        anyhow::Ok(())
    })();
    fyler_fsops::explorer_registry::notify_shell();
    if let Err(error) = &result {
        let _ = fs::write(directory.join("last-error.txt"), format!("{error:#}\n"));
    }
    result
}

pub(crate) fn command(argument: &str) -> Option<i32> {
    #[cfg(windows)]
    if matches!(
        argument,
        "--preview-folder-handler" | "--preview-folder-com"
    ) {
        return Some(
            match print_folder_preview(argument == "--preview-folder-com") {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{error:#}");
                    1
                }
            },
        );
    }
    let action = match argument {
        STATUS => Action::Inspect,
        REGISTER => Action::Register,
        RESTORE => Action::Restore,
        UNINSTALL => Action::Uninstall,
        "--logon-status" => Action::LogonInspect,
        "--register-logon" => Action::LogonRegister,
        "--restore-logon" => Action::LogonRestore,
        "--folder-handler-status" => Action::FolderInspect,
        "--try-folder-handler" => Action::FolderEnable,
        "--restore-folder-handler" => Action::FolderRestore,
        "--folder-com-status" => Action::FolderComInspect,
        "--try-folder-com" => Action::FolderComEnable,
        "--restore-folder-com" => Action::FolderComRestore,
        "--release-explorer-conflict" => Action::ReleaseContext,
        "--release-logon-conflict" => Action::ReleaseLogon,
        "--release-folder-handler-conflict" => Action::ReleaseFolder,
        "--release-folder-com-conflict" => Action::ReleaseFolderCom,
        _ => return None,
    };
    Some(match run(action) {
        Ok(status) => {
            if matches!(
                action,
                Action::Inspect
                    | Action::LogonInspect
                    | Action::FolderInspect
                    | Action::FolderComInspect
            ) {
                println!("{status}");
            }
            0
        }
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    })
}

#[cfg(windows)]
pub(crate) fn run(action: Action) -> anyhow::Result<&'static str> {
    let directory = fyler_fsops::known_folders::local_app_data()
        .context("Local AppData is unavailable")?
        .join("fyler")
        .join("explorer-integration");
    // A fresh installation can run recovery without creating a state directory.
    if !matches!(
        action,
        Action::Register | Action::LogonRegister | Action::FolderEnable | Action::FolderComEnable
    ) && !directory.try_exists()?
    {
        return Ok("Disabled");
    }
    let mut registry = ExplorerRegistry;
    if action == Action::Uninstall {
        let current = std::env::current_exe()?;
        let mut another = false;
        for feature in [
            Feature::FolderComTrial,
            Feature::FolderTrial,
            Feature::Logon,
            Feature::ContextMenu,
        ] {
            let store = Store::open_feature(&directory, feature)?;
            match store.restore_from_uninstaller(&mut registry, &current, same_registration_owner) {
                Ok(ours) => another |= !ours,
                Err(error) => {
                    let _ = fs::write(directory.join("last-error.txt"), format!("{error:#}\n"));
                    return Err(error);
                }
            }
        }
        fyler_fsops::explorer_registry::notify_shell();
        return Ok(if another {
            "Active for another executable"
        } else {
            "Disabled"
        });
    }
    let feature = if matches!(
        action,
        Action::LogonInspect | Action::LogonRegister | Action::LogonRestore | Action::ReleaseLogon
    ) {
        Feature::Logon
    } else if matches!(
        action,
        Action::FolderInspect
            | Action::FolderEnable
            | Action::FolderRestore
            | Action::ReleaseFolder
    ) {
        Feature::FolderTrial
    } else if matches!(
        action,
        Action::FolderComInspect
            | Action::FolderComEnable
            | Action::FolderComRestore
            | Action::ReleaseFolderCom
    ) {
        Feature::FolderComTrial
    } else {
        Feature::ContextMenu
    };
    let store = Store::open_feature(&directory, feature)?;
    let result = match action {
        Action::Inspect
        | Action::LogonInspect
        | Action::FolderInspect
        | Action::FolderComInspect => {
            let observed = store.status(&registry)?;
            if observed == feature.active()
                && let Some(record) = store.load()?
                && record.applied != feature.values(&std::env::current_exe()?)?
            {
                return Ok("Active for another executable");
            }
            return Ok(observed);
        }
        Action::Register => store.enable(&mut registry, feature.values(&std::env::current_exe()?)?),
        Action::LogonRegister => {
            ensure!(
                cfg!(target_env = "msvc") && !fyler_fsops::privilege::is_elevated()?,
                "Logon startup requires the standard-user Windows MSVC release"
            );
            ensure!(
                crate::config::load().0.keep_running,
                "Enable keep_running explicitly before registering logon startup"
            );
            store.enable(&mut registry, feature.values(&std::env::current_exe()?)?)
        }
        Action::FolderEnable | Action::FolderComEnable => {
            ensure!(
                cfg!(target_env = "msvc") && !fyler_fsops::privilege::is_elevated()?,
                "Folder handler trial requires the standard-user Windows MSVC release"
            );
            store.enable(&mut registry, feature.values(&std::env::current_exe()?)?)
        }
        Action::Restore
        | Action::LogonRestore
        | Action::FolderRestore
        | Action::FolderComRestore => store.restore(&mut registry),
        Action::ReleaseContext
        | Action::ReleaseLogon
        | Action::ReleaseFolder
        | Action::ReleaseFolderCom => store.release_conflict(&mut registry),
        Action::Uninstall => unreachable!(),
    };
    if feature != Feature::Logon {
        fyler_fsops::explorer_registry::notify_shell();
    }
    let result = result.and_then(|_| store.status(&registry));
    if let Err(error) = &result {
        let _ = fs::write(directory.join("last-error.txt"), format!("{error:#}\n"));
    }
    result
}

#[cfg(windows)]
fn same_registration_owner(stored: &Path, running: &Path) -> anyhow::Result<bool> {
    let installed = fyler_fsops::identity::capture_identity(running)?;
    let registered = fyler_fsops::identity::capture_identity(stored).context(
        "Could not verify which executable owns registration; use explicit recovery first",
    )?;
    if installed != registered {
        return Ok(false);
    }
    ensure!(
        fs::canonicalize(stored)? == fs::canonicalize(running)?,
        "Registration owner has a different executable path; use explicit recovery first"
    );
    Ok(true)
}

#[cfg(not(windows))]
fn run(_action: Action) -> anyhow::Result<&'static str> {
    anyhow::bail!("Explorer registration requires Windows")
}

#[cfg(any(test, all(windows, target_env = "msvc")))]
pub(crate) mod settings {
    use super::Action;

    #[derive(Debug, PartialEq, Eq)]
    pub enum Key {
        Consume,
        Close,
        Run(Action),
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Section {
        #[default]
        Menu,
        FolderCom,
        FolderCommand,
        Logon,
    }

    impl Section {
        const fn next(self) -> Self {
            match self {
                Self::Menu => Self::FolderCom,
                Self::FolderCom => Self::FolderCommand,
                Self::FolderCommand => Self::Logon,
                Self::Logon => Self::Menu,
            }
        }

        const fn actions(self) -> (Action, Action, Action) {
            match self {
                Self::Menu => (Action::Inspect, Action::Register, Action::Restore),
                Self::FolderCom => (
                    Action::FolderComInspect,
                    Action::FolderComEnable,
                    Action::FolderComRestore,
                ),
                Self::FolderCommand => (
                    Action::FolderInspect,
                    Action::FolderEnable,
                    Action::FolderRestore,
                ),
                Self::Logon => (
                    Action::LogonInspect,
                    Action::LogonRegister,
                    Action::LogonRestore,
                ),
            }
        }

        pub const fn display(self) -> (&'static str, &'static str, &'static str) {
            match self {
                Self::Menu => (
                    "Explorer context menu",
                    "Adds a separate menu item; the folder default and Win+E are unchanged.",
                    "--restore-explorer",
                ),
                Self::FolderCom => (
                    "Folder handler · COM trial",
                    "Only ordinary folders/drives for this user. Windows may not use this trial for every launch. Restore the CLI trial first.",
                    "--restore-folder-com",
                ),
                Self::FolderCommand => (
                    "Folder handler · CLI trial",
                    "Fallback for ordinary folders/drives. Windows may still use its own open verb. Restore the COM trial first.",
                    "--restore-folder-handler",
                ),
                Self::Logon => (
                    "Logon startup",
                    "Starts only the launch listener for this user. keep_running must be enabled separately.",
                    "--restore-logon",
                ),
            }
        }
    }

    #[derive(Default)]
    pub struct View {
        pub section: Section,
        pub result: Option<Result<&'static str, String>>,
        pub pending: Option<Action>,
    }

    impl View {
        pub fn key(&mut self, key: &str, control_only: bool) -> Key {
            let Some(result) = &self.result else {
                return Key::Consume;
            };
            if key == "escape" {
                return if self.pending.take().is_none() {
                    Key::Close
                } else {
                    Key::Consume
                };
            }
            if let Some(action) = self.pending {
                if control_only && key == "y" {
                    self.pending = None;
                    self.result = None;
                    return Key::Run(action);
                }
                return Key::Consume;
            }
            if key == "f2" || key == "f5" {
                if key == "f2" {
                    self.section = self.section.next();
                }
                self.result = None;
                return Key::Run(self.section.actions().0);
            }
            if control_only {
                let (_, enable, restore) = self.section.actions();
                self.pending = match (key, result) {
                    ("e", Ok("Disabled" | "Recovery pending")) => Some(enable),
                    ("r", Ok(status)) if *status != "Disabled" => Some(restore),
                    _ => None,
                };
            }
            Key::Consume
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    pub(super) struct TestRegistry {
        data: BTreeMap<(String, &'static str), Value>,
        fail_at: Option<usize>,
        race_at: Option<(usize, Value)>,
        writes: usize,
    }

    impl Registry for TestRegistry {
        fn replace_batch(&mut self, changes: &Changes<'_>) -> anyhow::Result<bool> {
            let mut staged = self.data.clone();
            for (slot, expected, value) in changes {
                let key = (slot.key.clone(), slot.name);
                if staged.get(&key) != *expected {
                    return Ok(false);
                }
                if let Some(value) = value {
                    staged.insert(key, (*value).clone());
                } else {
                    staged.remove(&key);
                }
            }
            self.writes += changes.len();
            self.data = staged;
            Ok(true)
        }

        fn read(&self, slot: &Slot) -> anyhow::Result<Option<Value>> {
            Ok(self.data.get(&(slot.key.clone(), slot.name)).cloned())
        }
        fn replace(
            &mut self,
            slot: &Slot,
            expected: Option<&Value>,
            value: Option<&Value>,
        ) -> anyhow::Result<bool> {
            ensure!(self.fail_at != Some(self.writes), "injected write failure");
            let key = (slot.key.clone(), slot.name);
            if self
                .race_at
                .as_ref()
                .is_some_and(|(index, _)| *index == self.writes)
            {
                let (_, outside) = self.race_at.take().unwrap();
                self.data.insert(key.clone(), outside);
            }
            if self.data.get(&key) != expected {
                return Ok(false);
            }
            self.writes += 1;
            if let Some(value) = value {
                self.data.insert(key, value.clone());
            } else {
                self.data.remove(&key);
            }
            Ok(true)
        }
    }

    #[test]
    fn inspecting_or_closing_settings_never_mutates_registration() {
        use settings::{Key, View};
        let mut view = View::default();
        assert_eq!(view.key("e", true), Key::Consume);
        view.result = Some(Ok("Disabled"));
        assert_eq!(view.key("y", true), Key::Consume);
        assert_eq!(view.key("e", true), Key::Consume);
        assert_eq!(view.key("escape", false), Key::Consume);
        assert_eq!(view.key("escape", false), Key::Close);
        assert_eq!(view.key("e", true), Key::Consume);
        assert_eq!(view.key("y", false), Key::Consume);
        assert_eq!(view.key("y", true), Key::Run(Action::Register));
        assert_eq!(view.key("y", true), Key::Consume);
        view.result = Some(Ok("Conflict"));
        assert_eq!(view.key("e", true), Key::Consume);
        assert_eq!(view.key("y", true), Key::Consume);
        assert_eq!(view.key("r", true), Key::Consume);
        assert_eq!(view.key("y", true), Key::Run(Action::Restore));
        view.result = Some(Err("status failed".into()));
        assert_eq!(view.key("e", true), Key::Consume);
        assert_eq!(view.key("y", true), Key::Consume);
        assert_eq!(view.key("f5", false), Key::Run(Action::Inspect));
    }

    #[test]
    fn settings_sections_do_not_enable_a_trial_without_separate_confirmation() {
        use settings::{Key, Section, View};
        let mut view = View {
            result: Some(Ok("Disabled")),
            ..Default::default()
        };
        assert_eq!(view.key("f2", false), Key::Run(Action::FolderComInspect));
        assert_eq!(view.section, Section::FolderCom);
        assert_eq!(view.section.display().2, "--restore-folder-com");
        assert_eq!(view.key("y", true), Key::Consume);
        view.result = Some(Ok("Disabled"));
        assert_eq!(view.key("e", true), Key::Consume);
        assert_eq!(view.key("f2", false), Key::Consume);
        assert_eq!(view.key("y", true), Key::Run(Action::FolderComEnable));
        view.result = Some(Ok("Trial values present"));
        assert_eq!(view.key("r", true), Key::Consume);
        assert_eq!(view.key("y", true), Key::Run(Action::FolderComRestore));
        view.result = Some(Ok("Disabled"));
        assert_eq!(view.key("f2", false), Key::Run(Action::FolderInspect));
        view.result = Some(Ok("Disabled"));
        assert_eq!(view.key("f2", false), Key::Run(Action::LogonInspect));
        view.result = Some(Ok("Disabled"));
        assert_eq!(view.key("y", true), Key::Consume);
    }

    #[cfg(not(windows))]
    #[test]
    fn only_explicit_commands_enter_registration() {
        assert_eq!(command("C:/ordinary"), None);
        assert_eq!(command(STATUS), Some(1));
    }

    #[test]
    fn restores_exact_value_types_after_repeated_enable_and_partial_writes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let applied = registration(Path::new("fyler.exe")).unwrap();
        let original_slot = slots().next().unwrap();
        let original = Value {
            kind: 3,
            bytes: vec![0, 7, 0],
        };
        let mut registry = TestRegistry::default();
        assert!(
            registry
                .replace(&original_slot, None, Some(&original))
                .unwrap()
        );
        registry.fail_at = Some(4);

        assert!(store.enable(&mut registry, applied.clone()).is_err());
        assert_eq!(store.status(&registry).unwrap(), "Recovery pending");
        registry.fail_at = None;
        store.enable(&mut registry, applied.clone()).unwrap();
        store.enable(&mut registry, applied).unwrap();
        assert_eq!(
            store.status(&registry).unwrap(),
            "Active (Explorer context-menu verb)"
        );
        store.restore(&mut registry).unwrap();
        assert_eq!(registry.read(&original_slot).unwrap(), Some(original));
        assert_eq!(registry.data.len(), 1);
        assert_eq!(store.status(&registry).unwrap(), "Disabled");
    }

    #[test]
    fn alternative_folder_handler_changes_only_its_verb_and_restores_prior_default() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_feature(directory.path(), Feature::FolderTrial).unwrap();
        let mut registry = TestRegistry::default();
        let slots = Feature::FolderTrial.slots();
        let exe = Path::new("fyler.exe");
        let previous = Value::string("prior.file.manager");
        assert!(registry.replace(&slots[2], None, Some(&previous)).unwrap());
        let target = Feature::FolderTrial.values(exe).unwrap();
        assert_eq!(Feature::FolderTrial.owner(&target).unwrap(), exe);
        store.enable(&mut registry, target.clone()).unwrap();
        assert_eq!(registry.read(&slots[2]).unwrap(), Some(target[2].clone()));
        assert!(
            store
                .restore_from_uninstaller(&mut registry, exe, |_, _| unreachable!())
                .unwrap()
        );
        assert_eq!(registry.read(&slots[2]).unwrap(), Some(previous.clone()));
        assert_eq!(registry.data.len(), 1);
        assert!(registry.replace(&slots[1], None, Some(&previous)).unwrap());
        assert!(store.enable(&mut registry, target).is_err());
        assert_eq!(registry.read(&slots[1]).unwrap(), Some(previous));
        assert!(store.load().unwrap().is_none());
    }

    #[test]
    fn moving_an_install_keeps_its_original_typed_backup_and_other_owners() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_feature(directory.path(), Feature::FolderComTrial).unwrap();
        let mut registry = TestRegistry::default();
        let old = Path::new("old/fyler.exe");
        let new = Path::new("new/fyler.exe");
        let original = Value::string("original directory verb");
        let default = Feature::FolderComTrial
            .slots()
            .into_iter()
            .find(folder_default::is_default)
            .unwrap();
        assert!(registry.replace(&default, None, Some(&original)).unwrap());
        store
            .enable(&mut registry, Feature::FolderComTrial.values(old).unwrap())
            .unwrap();
        store
            .retarget(&mut registry, Path::new("portable/fyler.exe"), new)
            .unwrap();
        assert_eq!(
            Feature::FolderComTrial
                .owner(&store.load().unwrap().unwrap().applied)
                .unwrap(),
            old
        );
        store.retarget(&mut registry, old, new).unwrap();
        let record = store.load().unwrap().unwrap();
        assert!(record.retarget.is_none());
        assert_eq!(Feature::FolderComTrial.owner(&record.applied).unwrap(), new);
        store
            .restore_from_uninstaller(&mut registry, new, |_, _| unreachable!())
            .unwrap();
        assert_eq!(registry.read(&default).unwrap(), Some(original));
    }

    #[test]
    fn an_interrupted_move_can_resume_or_restore_without_clobbering_a_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let feature = Feature::Logon;
        let store = Store::open_feature(directory.path(), feature).unwrap();
        let mut registry = TestRegistry::default();
        let old = Path::new("old/fyler.exe");
        let new = Path::new("new/fyler.exe");
        let previous = feature.values(old).unwrap();
        let next = feature.values(new).unwrap();
        store.enable(&mut registry, previous.clone()).unwrap();
        let mut record = store.load().unwrap().unwrap();
        record.retarget = Some(next.clone());
        store.save(&record, true).unwrap();
        let slot = feature.slots().pop().unwrap();
        assert!(
            registry
                .replace(&slot, Some(&previous[0]), Some(&next[0]))
                .unwrap()
        );
        // Registry commit reached disk, but this process never finalized the record.
        store.retarget(&mut registry, old, new).unwrap();
        store.restore(&mut registry).unwrap();
        assert_eq!(registry.read(&slot).unwrap(), None);
        store.enable(&mut registry, previous.clone()).unwrap();
        store.save(&record, true).unwrap();
        let outside = Value::string("other logon entry");
        assert!(
            registry
                .replace(&slot, Some(&previous[0]), Some(&outside))
                .unwrap()
        );
        assert!(store.retarget(&mut registry, old, new).is_err());
        assert!(store.restore(&mut registry).is_err());
        assert_eq!(registry.read(&slot).unwrap(), Some(outside.clone()));
        // Once the exact admitted new generation is back, the original
        // backup can still be restored without committing the pending move.
        assert!(
            registry
                .replace(&slot, Some(&outside), Some(&next[0]))
                .unwrap()
        );
        store.restore(&mut registry).unwrap();
        assert_eq!(registry.read(&slot).unwrap(), None);
    }

    #[test]
    fn released_conflict_preserves_outside_value_and_archives_prior_backup() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = TestRegistry::default();
        let store = Store::open_feature(directory.path(), Feature::FolderTrial).unwrap();
        let slots = Feature::FolderTrial.slots();
        let old = Value::string("previous Explorer handler");
        assert!(registry.replace(&slots[5], None, Some(&old)).unwrap());
        let values = Feature::FolderTrial.values(Path::new("fyler.exe")).unwrap();
        store.enable(&mut registry, values.clone()).unwrap();
        let new_owner = Value::string("other app changed the first directory default");
        assert!(
            registry
                .replace(&slots[2], Some(&values[2]), Some(&new_owner))
                .unwrap()
        );
        assert!(store.restore(&mut registry).is_err());
        store.release_conflict(&mut registry).unwrap();
        assert_eq!(registry.read(&slots[2]).unwrap(), Some(new_owner));
        assert_eq!(registry.read(&slots[5]).unwrap(), Some(old));
        assert_eq!(registry.data.len(), 2);
        assert!(store.load().unwrap().is_none());
        assert!(fs::read_dir(directory.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".retained.json")
        }));
    }

    #[test]
    fn a_stale_backup_publish_does_not_replace_the_previous_record() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let exact = registration(Path::new("fyler.exe")).unwrap();
        let record = Record {
            version: VERSION,
            before: vec![None; exact.len()],
            applied: exact,
            retarget: None,
        };
        store.record(&record).unwrap();
        let mut outsider = record;
        outsider.before[0] = Some(Value::string("new observation"));
        assert!(store.record(&outsider).is_err());
        assert!(store.load().unwrap().unwrap().before[0].is_none());
    }

    #[test]
    fn command_and_com_trials_never_share_a_live_default_backup() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = TestRegistry::default();
        let exe = Path::new("fyler.exe");
        {
            let com = Store::open_feature(directory.path(), Feature::FolderComTrial).unwrap();
            let target = Feature::FolderComTrial.values(exe).unwrap();
            assert_eq!(Feature::FolderComTrial.owner(&target).unwrap(), exe);
            com.enable(&mut registry, target).unwrap();
            assert!(
                registry
                    .data
                    .keys()
                    .any(|(key, value)| key.ends_with("LocalServer32") && value.is_empty())
            );
        }
        {
            let cli = Store::open_feature(directory.path(), Feature::FolderTrial).unwrap();
            assert!(
                cli.enable(&mut registry, Feature::FolderTrial.values(exe).unwrap())
                    .is_err()
            );
            assert!(cli.load().unwrap().is_none());
        }
        {
            let com = Store::open_feature(directory.path(), Feature::FolderComTrial).unwrap();
            com.restore(&mut registry).unwrap();
            assert!(registry.data.is_empty());
        }
    }

    #[test]
    fn folder_trial_does_not_publish_a_partial_handler_or_promote_another_callback() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_feature(directory.path(), Feature::FolderTrial).unwrap();
        let mut registry = TestRegistry::default();
        let guard = folder_default::competing_callbacks(false)
            .into_iter()
            .next()
            .unwrap();
        let external = Value::string("other callback");
        assert!(registry.replace(&guard, None, Some(&external)).unwrap());
        let target = Feature::FolderTrial.values(Path::new("fyler.exe")).unwrap();
        assert!(store.enable(&mut registry, target).is_err());
        assert_eq!(registry.data.len(), 1);
        assert_eq!(registry.read(&guard).unwrap(), Some(external));
        assert!(store.load().unwrap().is_some());
        store.restore(&mut registry).unwrap();
        assert_eq!(registry.data.len(), 1);
    }

    #[test]
    fn logon_has_a_separate_record_and_refuses_an_existing_entry() {
        let directory = tempfile::tempdir().unwrap();
        let portable = Path::new("portable/fyler.exe");
        {
            let context = Store::open(directory.path()).unwrap();
            let mut registry = TestRegistry::default();
            context
                .enable(&mut registry, registration(portable).unwrap())
                .unwrap();
        }
        let logon = Store::open_feature(directory.path(), Feature::Logon).unwrap();
        let logon_slot = Feature::Logon.slots().pop().unwrap();
        let mut registry = TestRegistry::default();
        let foreign = Value::string("known foreign command");
        assert!(registry.replace(&logon_slot, None, Some(&foreign)).unwrap());
        let own = Feature::Logon.values(portable).unwrap();
        assert!(logon.enable(&mut registry, own.clone()).is_err());
        assert_eq!(registry.read(&logon_slot).unwrap(), Some(foreign.clone()));
        assert!(logon.load().unwrap().is_none());
        assert!(registry.replace(&logon_slot, Some(&foreign), None).unwrap());
        logon.enable(&mut registry, own.clone()).unwrap();
        assert_eq!(Feature::Logon.owner(&own).unwrap(), portable);
        assert!(
            logon
                .restore_from_uninstaller(&mut registry, portable, |_, _| unreachable!())
                .unwrap()
        );
        assert_eq!(registry.read(&logon_slot).unwrap(), None);
        assert!(directory.path().join(Feature::ContextMenu.file()).exists());
        assert!(Feature::Logon.values(Path::new(&"a".repeat(261))).is_err());
    }

    #[test]
    fn silent_uninstall_leaves_other_executable_and_uncertain_owner_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut registry = TestRegistry::default();
        let portable = Path::new("portable/fyler.exe");
        let installed = Path::new("installed/fyler.exe");
        store
            .enable(&mut registry, registration(portable).unwrap())
            .unwrap();
        let count = registry.writes;
        assert!(
            !store
                .restore_from_uninstaller(&mut registry, installed, |a, b| {
                    assert_eq!(a, portable);
                    assert_eq!(b, installed);
                    Ok(false)
                })
                .unwrap()
        );
        assert_eq!(registry.writes, count);
        assert!(
            store
                .restore_from_uninstaller(&mut registry, installed, |_, _| {
                    anyhow::bail!("identity unavailable")
                })
                .is_err()
        );
        assert_eq!(registry.writes, count);
        assert!(store.load().unwrap().is_some());
        assert!(
            store
                .restore_from_uninstaller(&mut registry, installed, |_, _| Ok(true))
                .unwrap()
        );
        assert!(registry.data.is_empty());
    }

    #[test]
    fn concurrent_external_replacement_is_never_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let applied = registration(Path::new("fyler.exe")).unwrap();
        let outside = Value::string("changed after the observation");
        let mut registry = TestRegistry {
            race_at: Some((0, outside.clone())),
            ..Default::default()
        };
        let first = slots().next().unwrap();

        assert!(store.enable(&mut registry, applied.clone()).is_err());
        assert_eq!(registry.writes, 0);
        assert_eq!(registry.read(&first).unwrap(), Some(outside.clone()));
        assert!(store.load().unwrap().is_some());

        // A fresh owned registration is now raced while being restored.
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut registry = TestRegistry::default();
        store.enable(&mut registry, applied).unwrap();
        let last = slots().last().unwrap();
        registry.race_at = Some((registry.writes, outside.clone()));
        assert!(store.restore(&mut registry).is_err());
        assert_eq!(registry.read(&last).unwrap(), Some(outside));
        assert!(store.load().unwrap().is_some());
    }

    #[test]
    fn preserves_third_party_changes_and_the_recovery_record() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut registry = TestRegistry::default();
        store
            .enable(&mut registry, registration(Path::new("fyler.exe")).unwrap())
            .unwrap();
        let slot = slots().nth(2).unwrap();
        let outside = Value::string("replacement");
        registry
            .data
            .insert((slot.key.clone(), slot.name), outside.clone());
        assert_eq!(store.status(&registry).unwrap(), "Conflict");
        assert!(store.restore(&mut registry).is_err());
        assert_eq!(registry.read(&slot).unwrap(), Some(outside));
        assert_eq!(registry.data.len(), 1);
        assert!(store.load().unwrap().is_some());
    }
}
