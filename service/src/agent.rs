//! Agent core: configuration, run state, scheduler and job execution.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Local, Utc};
use tokio::sync::{Notify, watch};
use tracing::{error, info, warn};

use agent_common::config::Config;
use agent_common::ipc::Status;
use agent_common::paths;
use agent_common::schedule::{self, Due};
use agent_common::schedule::Schedule;
use agent_common::ipc::{RestoreEntry, RestoreRequest, RestoreTarget};
use agent_common::state::{
    AgentState, Outcome, PendingRetry, Progress, RestoreProgress, RestoreRecord, RunRecord, RunStats, Trigger,
};
use backup_core::restore::{self as restore_core, ArchiveAccessor, Destination, RemoteSnapshot, RestoreOptions};

const TICK: Duration = Duration::from_secs(30);
/// Wait after service start before a catch-up run (let the network come up).
const CATCH_UP_DELAY: Duration = Duration::from_secs(120);
/// Wake the computer this long before a backup is due, so the network is up.
const WAKE_LEAD: chrono::Duration = chrono::Duration::seconds(60);
/// An open snapshot for browsing is dropped after this long unused.
const BROWSE_IDLE: Duration = Duration::from_secs(5 * 60);

/// Copy an unreadable data file aside; returns a log suffix saying where.
fn kept_copy(path: &std::path::Path) -> String {
    match agent_common::util_fs::keep_unreadable(path) {
        Ok(bak) => format!(" (the unreadable file was copied to {})", bak.display()),
        Err(err) => {
            error!("{err:#}");
            String::new()
        }
    }
}

struct RunningJob {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct RunningRestore {
    progress: Arc<Mutex<RestoreProgress>>,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Inner {
    config: Config,
    state: AgentState,
    running: Option<RunningJob>,
    restore: Option<RunningRestore>,
    last_restore: Option<RestoreRecord>,
}

/// A snapshot kept open between browse requests, with its opened archives.
struct BrowseCache {
    time: i64,
    /// `Agent::config_gen` when it was opened.
    config_gen: u64,
    snapshot: RemoteSnapshot,
    archives: std::collections::HashMap<String, ArchiveAccessor>,
    last_used: std::time::Instant,
}

pub struct Agent {
    inner: Mutex<Inner>,
    wake: Notify,
    started: std::time::Instant,
    /// The service is stopping: a backup cancelled now was interrupted, not
    /// cancelled by the user.
    stopping: AtomicBool,
    /// Separate from `inner`: browsing waits on the network.
    browse: Mutex<Option<BrowseCache>>,
    /// Counts configuration changes (changed under `inner`), so a browse
    /// session of an old server or token is dropped without `set_config`
    /// having to wait for the browse lock.
    config_gen: AtomicU64,
}

impl Agent {
    pub fn load() -> Arc<Agent> {
        let config = match Config::load(&paths::config_path()) {
            Ok(c) => c,
            Err(err) => {
                // Saving settings would replace the file: keep a copy first.
                error!("{err:#} - using defaults{}", kept_copy(&paths::config_path()));
                Config::default()
            }
        };
        let state = match AgentState::load(&paths::state_path()) {
            Ok(s) => s,
            Err(err) => {
                // The next save replaces the file: keep a copy first.
                warn!("{err:#} - starting with empty history{}", kept_copy(&paths::state_path()));
                AgentState::default()
            }
        };
        Arc::new(Agent {
            inner: Mutex::new(Inner { config, state, running: None, restore: None, last_restore: None }),
            wake: Notify::new(),
            started: std::time::Instant::now(),
            stopping: AtomicBool::new(false),
            browse: Mutex::new(None),
            config_gen: AtomicU64::new(0),
        })
    }

    pub fn config(&self) -> Config {
        self.inner.lock().unwrap().config.clone()
    }

    /// Store a new configuration. `new_secret` replaces the stored secret if given.
    pub fn set_config(&self, mut config: Config, new_secret: Option<String>) -> Result<()> {
        config.server.normalize();
        let mut inner = self.inner.lock().unwrap();
        match new_secret.map(|s| s.trim().to_string()) {
            Some(secret) if !secret.is_empty() => config.server.set_secret(&secret)?,
            _ => config.server.secret_enc = inner.config.server.secret_enc.clone(),
        }
        // Sanity checks that would make the config unusable even when complete.
        for src in &config.backup.sources {
            if !std::path::Path::new(src.path.trim()).is_absolute() {
                bail!("source path '{}' must be absolute (e.g. C:\\Users\\Name)", src.path);
            }
        }
        if !config.server.fingerprint.trim().is_empty() {
            agent_common::util_fs::parse_fingerprint(&config.server.fingerprint)?;
        }
        backup_core::exclude::Excluder::new(&config.backup)?;

        config.save(&paths::config_path())?;
        inner.config = config;
        // A browse session may belong to the old server or token: the next
        // browse opens a new one. (Never wait for the browse lock here: a
        // browse can be waiting on the network.)
        self.config_gen.fetch_add(1, Ordering::SeqCst);
        drop(inner);
        info!("configuration updated");
        self.wake.notify_one();
        Ok(())
    }

    pub fn status(&self) -> Status {
        let inner = self.inner.lock().unwrap();
        let cfg = &inner.config;
        let config_error = cfg.validate().err().map(|e| e.to_string());
        let last_start = inner.state.last_run().map(|r| r.started.with_timezone(&Local));
        let next_run = if config_error.is_none() {
            cfg.schedule.next_run(Local::now(), last_start).map(|t| t.with_timezone(&Utc))
        } else {
            None
        };
        Status {
            version: agent_common::VERSION.to_string(),
            configured: config_error.is_none(),
            config_error,
            running: inner.running.is_some(),
            progress: inner.running.as_ref().map(|j| j.progress.lock().unwrap_or_else(|e| e.into_inner()).clone()),
            last_run: inner.state.last_run().cloned(),
            last_success: inner.state.last_success().cloned(),
            next_run,
            retry: inner.state.retry.filter(|_| cfg.schedule.enabled && cfg.schedule.retry_failed),
            retry_attempts: cfg.schedule.retry_attempts,
            schedule: schedule::describe(&cfg.schedule),
            server: if cfg.server.host.is_empty() {
                String::new()
            } else {
                let host = if cfg.server.port == 8007 {
                    cfg.server.host.clone()
                } else {
                    format!("{}:{}", cfg.server.host, cfg.server.port)
                };
                format!("{} on {host}", cfg.server.datastore)
            },
            history: inner.state.history.iter().take(20).cloned().collect(),
            restore: inner.restore.as_ref().map(|r| r.progress.lock().unwrap_or_else(|e| e.into_inner()).clone()),
            last_restore: inner.last_restore.clone(),
        }
    }

    /// Cancel the running backup or restore.
    pub fn cancel(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        if let Some(job) = &inner.running {
            job.cancel.store(true, Ordering::Relaxed);
            info!("cancel requested");
            true
        } else if let Some(job) = &inner.restore {
            job.cancel.store(true, Ordering::Relaxed);
            info!("restore cancel requested");
            true
        } else {
            false
        }
    }

    /// Start a backup on a dedicated thread.
    pub fn start_job(self: &Arc<Self>, trigger: Trigger) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if inner.running.is_some() {
            bail!("a backup is already running");
        }
        if inner.restore.is_some() {
            bail!("a restore is running; back up again when it has finished");
        }
        inner.config.validate()?;
        let config = inner.config.clone();
        let progress = Arc::new(Mutex::new(Progress { started: Some(Utc::now()), phase: "Starting".into(), ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));

        let agent = self.clone();
        let (p, c) = (progress.clone(), cancel.clone());
        let thread = std::thread::Builder::new().name("backup-job".into()).spawn(move || {
            let started = Utc::now();
            info!("backup started ({trigger:?})");
            // Don't let the computer go to sleep in the middle of a backup.
            let _awake = crate::wake::KeepAwake::new();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                backup_core::run_backup(&config, p.clone(), c.clone())
            }));
            let finished = Utc::now();
            let record = match result {
                Ok(Ok(outcome)) => {
                    let (o, mut msg) = if outcome.warnings.is_empty() {
                        (Outcome::Success, format!("Backup completed{}", if outcome.used_vss { "" } else { " (without VSS)" }))
                    } else {
                        (
                            Outcome::Warning,
                            format!("Completed with {} warning(s): {}", outcome.warnings.len(), outcome.warnings[0]),
                        )
                    };
                    if outcome.stats.online_only > 0 {
                        // Not a warning: their data lives in the cloud. But say so.
                        msg.push_str(&format!(
                            ". {} online-only file(s) not backed up (stored in the cloud)",
                            outcome.stats.online_only
                        ));
                        info!("{} online-only file(s) not backed up", outcome.stats.online_only);
                    }
                    info!(
                        "backup finished: {} files, {} total, {} uploaded",
                        outcome.stats.files,
                        agent_common::util::format_bytes(outcome.stats.total_bytes),
                        agent_common::util::format_bytes(outcome.stats.uploaded_bytes)
                    );
                    RunRecord { started, finished, trigger, outcome: o, message: msg, snapshot: outcome.snapshot, stats: outcome.stats }
                }
                Ok(Err(err)) => {
                    let cancelled = c.load(Ordering::Relaxed);
                    if cancelled {
                        warn!("backup cancelled");
                    } else {
                        error!("backup failed: {err:#}");
                    }
                    RunRecord {
                        started,
                        finished,
                        trigger,
                        outcome: if cancelled { Outcome::Cancelled } else { Outcome::Failed },
                        message: if cancelled { "Cancelled".into() } else { format!("{err:#}") },
                        snapshot: String::new(),
                        stats: p.lock().unwrap_or_else(|e| e.into_inner()).stats.clone(),
                    }
                }
                Err(_) => {
                    error!("backup job panicked");
                    RunRecord {
                        started,
                        finished,
                        trigger,
                        outcome: Outcome::Failed,
                        message: "internal error (panic) - see log".into(),
                        snapshot: String::new(),
                        stats: RunStats::default(),
                    }
                }
            };
            agent.finish_job(record);
        })?;

        inner.running = Some(RunningJob { progress, cancel, thread: Some(thread) });
        Ok(())
    }

    fn finish_job(&self, mut record: RunRecord) {
        let mut inner = self.inner.lock().unwrap();
        let interrupted = record.outcome == Outcome::Cancelled && self.stopping.load(Ordering::Relaxed);
        if interrupted {
            record.message = "Stopped because the service was shutting down".into();
        }
        let retry = next_retry(&inner.config.schedule, &record, inner.state.retry, interrupted);
        match retry {
            Some(r) if inner.state.retry != Some(r) => info!(
                "trying again at {} (retry {} of {})",
                r.at.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
                r.attempt,
                inner.config.schedule.retry_attempts
            ),
            None if record.outcome == Outcome::Failed && record.trigger != Trigger::Manual => {
                info!("no retries left for this backup")
            }
            _ => {}
        }
        inner.state.retry = retry;
        inner.state.push(record);
        if let Err(err) = inner.state.save(&paths::state_path()) {
            error!("{err:#}");
        }
        inner.running = None;
    }

    fn mark_slot(&self, slot: DateTime<Local>) {
        let mut inner = self.inner.lock().unwrap();
        inner.state.last_handled_slot = Some(slot.with_timezone(&Utc));
        if let Err(err) = inner.state.save(&paths::state_path()) {
            error!("{err:#}");
        }
    }

    // ------------------------------------------------------------ restore

    /// Snapshots of this computer's backup group, newest first, and where
    /// each archive is backed up from (for "original location").
    pub async fn list_snapshots(&self) -> Result<(Vec<agent_common::ipc::SnapshotSummary>, std::collections::BTreeMap<String, String>)> {
        let cfg = self.config();
        if !cfg.server.is_configured() {
            bail!("connect to your backup server first");
        }
        let params = pbs_client::ServerParams::from_config(&cfg.server, cfg.server.secret()?)?;
        let client = pbs_client::PbsClient::new(params)?;
        let list = client.list_snapshots(backup_core::BACKUP_TYPE, &cfg.backup.effective_backup_id()).await?;
        let snapshots = list
            .iter()
            .map(|s| agent_common::ipc::SnapshotSummary {
                time: s.backup_time,
                size: s.size,
                protected: s.protected,
                archives: s.file_names().into_iter().filter(|n| n.ends_with(".pxar.didx")).collect(),
            })
            .collect();
        let originals =
            cfg.backup.sources.iter().map(|s| (format!("{}.pxar.didx", s.effective_archive()), s.path.clone())).collect();
        Ok((snapshots, originals))
    }

    /// List one folder of an archive. Blocking: call from `spawn_blocking`.
    pub fn browse(&self, time: i64, archive: &str, path: &str) -> Result<Vec<RestoreEntry>> {
        let mut cache = self.browse.lock().unwrap_or_else(|e| e.into_inner());
        // One retry with a fresh session: the server may have dropped an idle one.
        for attempt in 0..2 {
            let (config, config_gen) = {
                let inner = self.inner.lock().unwrap();
                (inner.config.clone(), self.config_gen.load(Ordering::SeqCst))
            };
            let fresh = cache.as_ref().is_none_or(|c| c.time != time || c.config_gen != config_gen);
            if fresh {
                *cache = None;
                let snapshot = RemoteSnapshot::open(&config, time)?;
                *cache = Some(BrowseCache {
                    time,
                    config_gen,
                    snapshot,
                    archives: Default::default(),
                    last_used: std::time::Instant::now(),
                });
            }
            let c = cache.as_mut().unwrap();
            c.last_used = std::time::Instant::now();
            let res = (|| {
                if !c.archives.contains_key(archive) {
                    let acc = c.snapshot.open_archive(archive, 0)?;
                    c.archives.insert(archive.to_string(), acc);
                }
                restore_core::list_dir(&c.archives[archive], path)
            })();
            match res {
                Err(err) if !fresh && attempt == 0 => {
                    warn!("browsing failed ({err:#}), reopening the snapshot");
                    *cache = None;
                }
                other => return other,
            }
        }
        unreachable!()
    }

    fn expire_browse(&self) {
        // try_lock: never wait behind a browse that is downloading.
        if let Ok(mut cache) = self.browse.try_lock() {
            if cache.as_ref().is_some_and(|c| c.last_used.elapsed() > BROWSE_IDLE) {
                *cache = None;
            }
        }
    }

    /// Start a restore on a dedicated thread.
    pub fn start_restore(self: &Arc<Self>, req: RestoreRequest) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if inner.running.is_some() {
            bail!("a backup is running; restore when it has finished");
        }
        if inner.restore.is_some() {
            bail!("a restore is already running");
        }
        if !inner.config.server.is_configured() {
            bail!("connect to your backup server first");
        }
        if req.paths.is_empty() {
            bail!("nothing selected to restore");
        }
        let (dest, target_text) = match &req.target {
            RestoreTarget::Original => {
                let source = inner
                    .config
                    .backup
                    .sources
                    .iter()
                    .find(|s| format!("{}.pxar.didx", s.effective_archive()) == req.archive)
                    .ok_or_else(|| {
                        anyhow::anyhow!("no folder in the settings backs up to {}; restore to a folder instead", req.archive)
                    })?;
                (Destination::Original(source.path.clone().into()), format!("{} (original location)", source.path))
            }
            RestoreTarget::Folder { path } => {
                let p = std::path::PathBuf::from(path.trim());
                if !p.is_absolute() {
                    bail!("choose a full folder path, such as D:\\Restored");
                }
                (Destination::Folder(p), path.trim().to_string())
            }
        };
        let config = inner.config.clone();
        let progress = Arc::new(Mutex::new(RestoreProgress {
            started: Some(Utc::now()),
            snapshot_time: req.time,
            target: target_text.clone(),
            ..Default::default()
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let agent = self.clone();
        let (p, c) = (progress.clone(), cancel.clone());
        let thread = std::thread::Builder::new().name("restore-job".into()).spawn(move || {
            let started = Utc::now();
            let _awake = crate::wake::KeepAwake::new();
            info!("restore started: {} from {} snapshot {} to {target_text}", req.paths.join(", "), req.archive, req.time);
            let opts = RestoreOptions { overwrite: req.overwrite, permissions: req.permissions };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<_> {
                let snapshot = RemoteSnapshot::open(&config, req.time)?;
                let acc = snapshot.open_archive(&req.archive, restore_core::RESTORE_READ_AHEAD)?;
                restore_core::restore(&acc, &req.paths, &dest, opts, &c, &p)
            }));
            let stats = p.lock().unwrap_or_else(|e| e.into_inner()).stats.clone();
            let (outcome, message, stats) = match result {
                Ok(Ok(out)) => {
                    let summary = format!(
                        "{} file(s), {}",
                        out.stats.files,
                        agent_common::util::format_bytes(out.stats.bytes)
                    );
                    let skipped = if out.stats.skipped > 0 {
                        format!(", {} left as they were", out.stats.skipped)
                    } else {
                        String::new()
                    };
                    if out.warnings.is_empty() {
                        (Outcome::Success, format!("Restored {summary}{skipped}"), out.stats)
                    } else {
                        let msg = format!("Restored {summary} with {} problem(s): {}", out.stats.errors, out.warnings[0]);
                        (Outcome::Warning, msg, out.stats)
                    }
                }
                Ok(Err(err)) if c.load(Ordering::Relaxed) => {
                    warn!("restore cancelled: {err:#}");
                    (Outcome::Cancelled, "Cancelled".to_string(), stats)
                }
                Ok(Err(err)) => {
                    error!("restore failed: {err:#}");
                    (Outcome::Failed, format!("{err:#}"), stats)
                }
                Err(_) => {
                    error!("restore job panicked");
                    (Outcome::Failed, "internal error (panic) - see log".to_string(), stats)
                }
            };
            info!("restore finished: {message}");
            let record = RestoreRecord {
                started,
                finished: Utc::now(),
                outcome,
                message,
                snapshot_time: req.time,
                target: target_text,
                stats,
            };
            let mut inner = agent.inner.lock().unwrap();
            inner.last_restore = Some(record);
            inner.restore = None;
        })?;
        inner.restore = Some(RunningRestore { progress, cancel, thread: Some(thread) });
        Ok(())
    }

    /// Wake the scheduler now (e.g. the computer woke up for a backup).
    pub fn wake_scheduler(&self) {
        self.wake.notify_one();
    }

    /// When the computer should wake from sleep for the next scheduled backup
    /// or retry, if waking is turned on. Always in the future.
    pub fn next_wake(&self) -> Option<DateTime<Utc>> {
        let inner = self.inner.lock().unwrap();
        let sc = &inner.config.schedule;
        if !sc.enabled || !sc.wake_to_run || inner.config.validate().is_err() {
            return None;
        }
        let now = Utc::now();
        let last_start = inner.state.last_run().map(|r| r.started.with_timezone(&Local));
        let next = sc.next_run(Local::now(), last_start).map(|t| t.with_timezone(&Utc));
        let retry = inner.state.retry.filter(|_| sc.retry_failed).map(|r| r.at);
        [next, retry].into_iter().flatten().map(|t| t - WAKE_LEAD).filter(|t| *t > now).min()
    }

    fn clear_retry(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.state.retry.take().is_some() {
            info!("pending retry dropped (retries or the schedule were turned off)");
            if let Err(err) = inner.state.save(&paths::state_path()) {
                error!("{err:#}");
            }
        }
    }

    /// One scheduler decision.
    fn tick(self: &Arc<Self>) {
        let (sched, configured, handled, last_start, retry) = {
            let inner = self.inner.lock().unwrap();
            if inner.running.is_some() || inner.restore.is_some() {
                return;
            }
            (
                inner.config.schedule.clone(),
                inner.config.validate().is_ok(),
                inner.state.last_handled_slot.map(|t| t.with_timezone(&Local)),
                inner.state.last_run().map(|r| r.started.with_timezone(&Local)),
                inner.state.retry,
            )
        };
        let now = Local::now();
        match schedule::due(&sched, now, handled, last_start) {
            Due::No => self.tick_retry(&sched, configured, retry),
            Due::Skip { slot } => {
                info!("schedule slot {slot} skipped (missed or first start)");
                self.mark_slot(slot);
                self.tick_retry(&sched, configured, retry);
            }
            Due::Run { slot, catch_up } => {
                if !configured {
                    // Not set up yet: don't run, don't spam the history.
                    if let Some(slot) = slot {
                        self.mark_slot(slot);
                    }
                    return;
                }
                if catch_up && self.started.elapsed() < CATCH_UP_DELAY {
                    return; // try again on a later tick
                }
                let trigger = if catch_up { Trigger::CatchUp } else { Trigger::Scheduled };
                match self.start_job(trigger) {
                    Ok(()) => {
                        if let Some(slot) = slot {
                            self.mark_slot(slot);
                        }
                    }
                    Err(err) => warn!("scheduled backup not started: {err:#}"),
                }
            }
        }
    }

    /// Start a pending retry once it is due. A regular scheduled run takes
    /// precedence, so this is only called when none is due.
    fn tick_retry(self: &Arc<Self>, sched: &Schedule, configured: bool, retry: Option<PendingRetry>) {
        let Some(retry) = retry else { return };
        if !sched.enabled || !sched.retry_failed {
            self.clear_retry();
            return;
        }
        if !configured || Utc::now() < retry.at || self.started.elapsed() < CATCH_UP_DELAY {
            return;
        }
        if let Err(err) = self.start_job(Trigger::Retry) {
            warn!("retry not started: {err:#}");
        }
    }

    pub async fn scheduler(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        loop {
            self.tick();
            self.expire_browse();
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {}
                _ = self.wake.notified() => {}
                _ = shutdown.changed() => break,
            }
        }
    }

    /// Cancel a running job and wait (bounded) for it to stop.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let thread = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(job) = inner.restore.as_mut() {
                job.cancel.store(true, Ordering::Relaxed);
            }
            let restore_thread = inner.restore.as_mut().and_then(|j| j.thread.take());
            match inner.running.as_mut() {
                Some(job) => {
                    job.cancel.store(true, Ordering::Relaxed);
                    job.thread.take()
                }
                None => restore_thread,
            }
        };
        if let Some(thread) = thread {
            info!("waiting for running backup to stop");
            let deadline = std::time::Instant::now() + Duration::from_secs(25);
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// The retry to keep after a run finished.
///
/// A failed scheduled (or catch-up, or retry) run gets the next retry, until
/// they run out. So does one interrupted by the service stopping, e.g. for a
/// restart. A success clears any pending retry. A manual run that failed or
/// was cancelled leaves a pending retry alone; a cancelled scheduled run
/// drops it (the user stopped it on purpose).
pub fn next_retry(sched: &Schedule, record: &RunRecord, pending: Option<PendingRetry>, interrupted: bool) -> Option<PendingRetry> {
    let failed = record.outcome == Outcome::Failed || interrupted;
    match (failed, record.trigger) {
        (true, Trigger::Manual) => pending,
        (false, Trigger::Manual) if record.outcome == Outcome::Cancelled => pending,
        (false, _) => None,
        (true, trigger) => {
            let attempt = if trigger == Trigger::Retry { pending.map_or(0, |p| p.attempt) + 1 } else { 1 };
            sched.retry_delay(attempt).map(|delay| PendingRetry { attempt, at: record.finished + delay })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(trigger: Trigger, outcome: Outcome) -> RunRecord {
        let t = "2026-03-10T02:00:00Z".parse::<DateTime<Utc>>().unwrap();
        RunRecord {
            started: t,
            finished: t,
            trigger,
            outcome,
            message: String::new(),
            snapshot: String::new(),
            stats: RunStats::default(),
        }
    }

    #[test]
    fn retries_count_up_then_stop() {
        let s = Schedule::default();
        let failed = record(Trigger::Scheduled, Outcome::Failed);
        let r1 = next_retry(&s, &failed, None, false).unwrap();
        assert_eq!(r1.attempt, 1);
        assert_eq!(r1.at - failed.finished, chrono::Duration::minutes(15));
        let r2 = next_retry(&s, &record(Trigger::Retry, Outcome::Failed), Some(r1), false).unwrap();
        assert_eq!((r2.attempt, (r2.at - failed.finished).num_minutes()), (2, 30));
        let r3 = next_retry(&s, &record(Trigger::Retry, Outcome::Failed), Some(r2), false).unwrap();
        assert_eq!(r3.attempt, 3);
        assert_eq!(next_retry(&s, &record(Trigger::Retry, Outcome::Failed), Some(r3), false), None);
        // A new scheduled failure starts counting again.
        assert_eq!(next_retry(&s, &failed, Some(r3), false).unwrap().attempt, 1);
    }

    #[test]
    fn success_and_cancel() {
        let s = Schedule::default();
        let pending = next_retry(&s, &record(Trigger::Scheduled, Outcome::Failed), None, false);
        assert!(pending.is_some());
        assert_eq!(next_retry(&s, &record(Trigger::Retry, Outcome::Success), pending, false), None);
        assert_eq!(next_retry(&s, &record(Trigger::Manual, Outcome::Warning), pending, false), None);
        assert_eq!(next_retry(&s, &record(Trigger::Manual, Outcome::Failed), pending, false), pending);
        assert_eq!(next_retry(&s, &record(Trigger::Manual, Outcome::Cancelled), pending, false), pending);
        assert_eq!(next_retry(&s, &record(Trigger::Scheduled, Outcome::Cancelled), pending, false), None);
        // Interrupted by a service stop: try again.
        let r = next_retry(&s, &record(Trigger::Scheduled, Outcome::Cancelled), None, true).unwrap();
        assert_eq!(r.attempt, 1);
        // Retries off.
        let off = Schedule { retry_failed: false, ..Schedule::default() };
        assert_eq!(next_retry(&off, &record(Trigger::Scheduled, Outcome::Failed), None, false), None);
    }
}
