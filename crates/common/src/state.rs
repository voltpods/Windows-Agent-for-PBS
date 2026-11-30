//! Persistent run state (`state.json`) and live progress.

use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_HISTORY: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AgentState {
    /// Last fixed schedule slot that was run or deliberately skipped.
    pub last_handled_slot: Option<DateTime<Utc>>,
    /// Most recent runs, newest first.
    pub history: Vec<RunRecord>,
}

impl AgentState {
    pub fn load(path: &Path) -> AgentState {
        std::fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let data = serde_json::to_vec_pretty(self)?;
        crate::util_fs::atomic_write(path, &data).context("unable to save state")
    }

    pub fn push(&mut self, record: RunRecord) {
        self.history.insert(0, record);
        self.history.truncate(MAX_HISTORY);
    }

    pub fn last_run(&self) -> Option<&RunRecord> {
        self.history.first()
    }

    pub fn last_success(&self) -> Option<&RunRecord> {
        self.history.iter().find(|r| r.outcome == Outcome::Success)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    Scheduled,
    CatchUp,
    Manual,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Success,
    /// Completed, but some files could not be read.
    Warning,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub started: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub trigger: Trigger,
    pub outcome: Outcome,
    /// Error or summary message.
    pub message: String,
    /// Snapshot path on the server, e.g. `host/desktop/2026-03-10T02:00:00Z`.
    #[serde(default)]
    pub snapshot: String,
    #[serde(default)]
    pub stats: RunStats,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RunStats {
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub errors: u64,
    /// Symlinks and junctions stored as links.
    pub links: u64,
    /// Cloud "online-only" files not backed up (their data lives in the cloud).
    pub online_only: u64,
    /// Total size of the archive streams.
    pub total_bytes: u64,
    /// Bytes of chunks that had to be uploaded (before compression).
    pub new_bytes: u64,
    /// Bytes actually sent over the wire (compressed).
    pub uploaded_bytes: u64,
    /// Bytes of chunks reused from the previous snapshot.
    pub reused_bytes: u64,
}

/// Live progress of a running backup.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Progress {
    pub started: Option<DateTime<Utc>>,
    pub phase: String,
    pub current_archive: String,
    pub current_path: String,
    pub stats: RunStats,
}
