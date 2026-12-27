//! Versioned contract for the generated rename fixture.

use serde::{Deserialize, Serialize};

use crate::undo::FileIdentity;

pub const VERSION: u32 = 1;
pub const CONTENT: &[u8] = b"fyler issue 104 rename fixture\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FixtureName {
    Original,
    Renamed,
}

impl FixtureName {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Original => "a.txt",
            Self::Renamed => "b.txt",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureIdentity {
    pub parent: FileIdentity,
    pub file: FileIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Rename,
    Undo { rename_id: u64 },
}

impl Action {
    pub const fn names(self) -> (FixtureName, FixtureName) {
        match self {
            Self::Rename => (FixtureName::Original, FixtureName::Renamed),
            Self::Undo { .. } => (FixtureName::Renamed, FixtureName::Original),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub version: u32,
    pub pane: u64,
    pub engine_generation: u64,
    pub baseline_version: u64,
    pub changedtick: u64,
    pub entry: u64,
    pub identity: FixtureIdentity,
    pub action: Action,
}

/// The GUI sends this only after the user confirms the displayed plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedRequest {
    pub id: u64,
    pub plan: Plan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Accepted,
    Running,
    Cancelled,
    Unapplied,
    Completed,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub request: ApprovedRequest,
    pub state: JobState,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Observation {
    Missing,
    Fixture,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Inspect,
    Submit(ApprovedRequest),
    Status(u64),
    Cancel(u64),
    /// Close an uncertain submission without risking a late execution.
    Withdraw(ApprovedRequest),
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Fixture {
        identity: FixtureIdentity,
        original: Observation,
        renamed: Observation,
        history: Vec<Job>,
        recovery_issue: Option<String>,
    },
    Status(Option<Job>),
    Stopping,
    Rejected(String),
}
