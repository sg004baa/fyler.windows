//! Reversible per-user registration for the Explorer command-line verb.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

#[cfg(any(windows, test))]
mod folder_default;

#[cfg(windows)]
fn print_folder_preview() -> anyhow::Result<()> {
    for line in folder_default::preview(&ExplorerRegistry, &std::env::current_exe()?)? {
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
}

trait Registry {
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
}

impl Feature {
    fn slots(self) -> Vec<Slot> {
        match self {
            Self::ContextMenu => slots().collect(),
            Self::Logon => vec![Slot {
                key: r"Software\Microsoft\Windows\CurrentVersion\Run".into(),
                name: "fyler.start-resident.93358674",
            }],
        }
    }

    fn values(self, exe: &Path) -> anyhow::Result<Vec<Value>> {
        match self {
            Self::ContextMenu => registration(exe),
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
            Self::ContextMenu => &values[1],
            Self::Logon => &values[0],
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
        }
    }

    const fn active(self) -> &'static str {
        match self {
            Self::ContextMenu => ACTIVE,
            Self::Logon => "Active (logon startup; Windows policy still applies)",
        }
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
                && record.applied.len() == count,
            "Unsupported Explorer recovery record"
        );
        Ok(Some(record))
    }

    fn record(&self, record: &Record) -> anyhow::Result<()> {
        let data = serde_json::to_vec(record)?;
        ensure!(
            data.len() as u64 <= MAX_RECORD_BYTES,
            "Explorer recovery record is too large"
        );
        let temporary = self.path.with_extension("pending");
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, &self.path)
            .context("Save the Explorer recovery record before changing the registry")
    }

    fn enable(&self, registry: &mut impl Registry, applied: Vec<Value>) -> anyhow::Result<()> {
        let record = match self.load()? {
            Some(record) => {
                ensure!(
                    record.applied == applied,
                    "Restore the previous Explorer registration before registering another executable"
                );
                record
            }
            None => {
                let before = self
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
                let record = Record {
                    version: VERSION,
                    before,
                    applied,
                };
                self.record(&record)?;
                record
            }
        };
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

    fn restore_from_uninstaller(
        &self,
        registry: &mut impl Registry,
        current: &Path,
        same_file: impl FnOnce(&Path, &Path) -> anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        let Some(record) = self.load()? else {
            return Ok(true);
        };
        if record.applied != self.feature.values(current)? {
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
}

pub(crate) fn command(argument: &str) -> Option<i32> {
    #[cfg(windows)]
    if argument == "--preview-folder-handler" {
        return Some(match print_folder_preview() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error:#}");
                1
            }
        });
    }
    let action = match argument {
        STATUS => Action::Inspect,
        REGISTER => Action::Register,
        RESTORE => Action::Restore,
        UNINSTALL => Action::Uninstall,
        "--logon-status" => Action::LogonInspect,
        "--register-logon" => Action::LogonRegister,
        "--restore-logon" => Action::LogonRestore,
        _ => return None,
    };
    Some(match run(action) {
        Ok(status) => {
            if matches!(action, Action::Inspect | Action::LogonInspect) {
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
    if !matches!(action, Action::Register | Action::LogonRegister) && !directory.try_exists()? {
        return Ok("Disabled");
    }
    let mut registry = ExplorerRegistry;
    if action == Action::Uninstall {
        let current = std::env::current_exe()?;
        let mut another = false;
        for feature in [Feature::Logon, Feature::ContextMenu] {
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
        Action::LogonInspect | Action::LogonRegister | Action::LogonRestore
    ) {
        Feature::Logon
    } else {
        Feature::ContextMenu
    };
    let store = Store::open_feature(&directory, feature)?;
    let result = match action {
        Action::Inspect | Action::LogonInspect => {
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
        Action::Restore | Action::LogonRestore => store.restore(&mut registry),
        Action::Uninstall => unreachable!(),
    };
    if feature == Feature::ContextMenu {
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

    #[derive(Default)]
    pub struct View {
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
            if key == "f5" {
                self.result = None;
                return Key::Run(Action::Inspect);
            }
            if control_only {
                self.pending = match (key, result) {
                    ("e", Ok("Disabled" | "Recovery pending")) => Some(Action::Register),
                    ("r", Ok(status)) if *status != "Disabled" => Some(Action::Restore),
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
