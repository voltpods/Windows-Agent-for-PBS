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
    /// A retry of a failed scheduled backup that is waiting to run.
    pub retry: Option<PendingRetry>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingRetry {
    /// Which retry this is (1 = the first).
    pub attempt: u32,
    /// When it runs.
    pub at: DateTime<Utc>,
}

impl AgentState {
    /// Load `state.json`. A missing file gives the default state; an
    /// unreadable or unparsable one is an error, so the caller can keep a copy
    /// before anything is saved over it. A UTF-8 BOM (PowerShell 5.1) is accepted.
    pub fn load(path: &Path) -> Result<AgentState> {
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(AgentState::default()),
            Err(err) => return Err(err).with_context(|| format!("unable to read {path:?}")),
        };
        let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data);
        serde_json::from_slice(data).with_context(|| format!("invalid state file {path:?}"))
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
    /// Another try after a failed scheduled backup.
    Retry,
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

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct RestoreStats {
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    /// Bytes of file data written.
    pub bytes: u64,
    /// Entries left alone (they existed and replacing was off, or special files).
    pub skipped: u64,
    pub errors: u64,
}

/// Live progress of a running restore.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RestoreProgress {
    pub started: Option<DateTime<Utc>>,
    /// Snapshot time (Unix seconds) being restored from.
    pub snapshot_time: i64,
    /// Where the files go: a folder, or "original location".
    pub target: String,
    pub current_path: String,
    pub stats: RestoreStats,
}

/// A finished restore (kept in memory by the service, not in the history).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreRecord {
    pub started: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub outcome: Outcome,
    pub message: String,
    pub snapshot_time: i64,
    pub target: String,
    #[serde(default)]
    pub stats: RestoreStats,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("pbs-agent-{name}-{}.json", std::process::id()))
    }

    #[test]
    fn load_missing_is_default() {
        let s = AgentState::load(&temp("missing")).unwrap();
        assert!(s.history.is_empty() && s.last_handled_slot.is_none());
    }

    #[test]
    fn load_tolerates_bom() {
        let path = temp("state-bom");
        let mut data = b"\xef\xbb\xbf".to_vec();
        data.extend_from_slice(br#"{"last_handled_slot":"2026-03-10T02:00:00Z","history":[]}"#);
        std::fs::write(&path, data).unwrap();
        let s = AgentState::load(&path).unwrap();
        assert!(s.last_handled_slot.is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_rejects_garbage() {
        let path = temp("state-garbage");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(AgentState::load(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
