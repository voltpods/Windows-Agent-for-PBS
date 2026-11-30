//! Agent core: configuration, run state, scheduler and job execution.

use std::sync::atomic::{AtomicBool, Ordering};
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
use agent_common::state::{AgentState, Outcome, Progress, RunRecord, RunStats, Trigger};

const TICK: Duration = Duration::from_secs(30);
/// Wait after service start before a catch-up run (let the network come up).
const CATCH_UP_DELAY: Duration = Duration::from_secs(120);

struct RunningJob {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Inner {
    config: Config,
    state: AgentState,
    running: Option<RunningJob>,
}

pub struct Agent {
    inner: Mutex<Inner>,
    wake: Notify,
    started: std::time::Instant,
}

impl Agent {
    pub fn load() -> Arc<Agent> {
        let config = match Config::load(&paths::config_path()) {
            Ok(c) => c,
            Err(err) => {
                error!("{err:#} - using defaults");
                Config::default()
            }
        };
        let state = AgentState::load(&paths::state_path());
        Arc::new(Agent {
            inner: Mutex::new(Inner { config, state, running: None }),
            wake: Notify::new(),
            started: std::time::Instant::now(),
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
            progress: inner.running.as_ref().map(|j| j.progress.lock().unwrap().clone()),
            last_run: inner.state.last_run().cloned(),
            last_success: inner.state.last_success().cloned(),
            next_run,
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
        }
    }

    pub fn cancel(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        if let Some(job) = &inner.running {
            job.cancel.store(true, Ordering::Relaxed);
            info!("cancel requested");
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
        inner.config.validate()?;
        let config = inner.config.clone();
        let progress = Arc::new(Mutex::new(Progress { started: Some(Utc::now()), phase: "Starting".into(), ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));

        let agent = self.clone();
        let (p, c) = (progress.clone(), cancel.clone());
        let thread = std::thread::Builder::new().name("backup-job".into()).spawn(move || {
            let started = Utc::now();
            info!("backup started ({trigger:?})");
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
                        stats: p.lock().unwrap().stats.clone(),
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

    fn finish_job(&self, record: RunRecord) {
        let mut inner = self.inner.lock().unwrap();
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

    /// One scheduler decision.
    fn tick(self: &Arc<Self>) {
        let (sched, configured, handled, last_start) = {
            let inner = self.inner.lock().unwrap();
            if inner.running.is_some() {
                return;
            }
            (
                inner.config.schedule.clone(),
                inner.config.validate().is_ok(),
                inner.state.last_handled_slot.map(|t| t.with_timezone(&Local)),
                inner.state.last_run().map(|r| r.started.with_timezone(&Local)),
            )
        };
        let now = Local::now();
        match schedule::due(&sched, now, handled, last_start) {
            Due::No => {}
            Due::Skip { slot } => {
                info!("schedule slot {slot} skipped (missed or first start)");
                self.mark_slot(slot);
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

    pub async fn scheduler(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        loop {
            self.tick();
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {}
                _ = self.wake.notified() => {}
                _ = shutdown.changed() => break,
            }
        }
    }

    /// Cancel a running job and wait (bounded) for it to stop.
    pub fn shutdown(&self) {
        let thread = {
            let mut inner = self.inner.lock().unwrap();
            match inner.running.as_mut() {
                Some(job) => {
                    job.cancel.store(true, Ordering::Relaxed);
                    job.thread.take()
                }
                None => None,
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
