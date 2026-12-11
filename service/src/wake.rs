//! Sleep and wake: wake the computer shortly before a scheduled backup or
//! retry (`schedule.wake_to_run`), and keep it awake while a backup runs.
//!
//! The wake time comes from [`Agent::next_wake`]. A dedicated thread keeps a
//! waitable timer armed with `fResume` for it, and re-checks the time every
//! [`POLL`]. Windows wakes the computer for the timer only if wake timers are
//! allowed in the power plan ("Allow wake timers"), which is the default on
//! mains power for most desktops but often not for laptops on battery.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use tokio::sync::watch;
use tracing::{error, info, warn};
use windows::Win32::Foundation::{CloseHandle, ERROR_NOT_SUPPORTED, GetLastError, HANDLE, SetLastError, WAIT_OBJECT_0, WIN32_ERROR};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::Threading::{
    CancelWaitableTimer, CreateWaitableTimerExW, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::PCWSTR;

use crate::agent::Agent;

/// How often the wake time is re-checked (and the shutdown flag looked at).
const POLL: Duration = Duration::from_secs(30);
/// After a timer wake, hold the computer awake this long so the backup can
/// start. Unattended wakes otherwise go back to sleep after about 2 minutes.
const HOLD_AFTER_WAKE: Duration = Duration::from_secs(5 * 60);

/// Keeps the computer from sleeping while alive (per thread).
pub struct KeepAwake;

impl KeepAwake {
    pub fn new() -> KeepAwake {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        KeepAwake
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

/// Start the wake-timer thread. It stops when `shutdown` turns true.
pub fn spawn(agent: Arc<Agent>, shutdown: watch::Receiver<bool>) {
    let res = std::thread::Builder::new().name("wake-timer".into()).spawn(move || {
        let timer = match unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0) } {
            Ok(h) => h,
            Err(err) => {
                error!("unable to create the wake timer: {err}");
                return;
            }
        };
        run(&agent, &shutdown, timer);
        unsafe {
            let _ = CancelWaitableTimer(timer);
            let _ = CloseHandle(timer);
        }
    });
    if let Err(err) = res {
        error!("unable to start the wake-timer thread: {err}");
    }
}

fn run(agent: &Agent, shutdown: &watch::Receiver<bool>, timer: HANDLE) {
    let mut armed: Option<DateTime<Utc>> = None;
    let mut hold_until: Option<Instant> = None;
    while !*shutdown.borrow() {
        let target = agent.next_wake();
        if target != armed {
            match target {
                Some(t) => match arm(timer, t) {
                    Ok(true) => info!("wake timer set for {}", t.with_timezone(&Local).format("%Y-%m-%d %H:%M")),
                    Ok(false) => warn!("this computer can't be woken from sleep by a timer"),
                    Err(err) => error!("unable to set the wake timer: {err}"),
                },
                None => {
                    if armed.is_some() {
                        unsafe {
                            let _ = CancelWaitableTimer(timer);
                        }
                        info!("wake timer cleared");
                    }
                }
            }
            armed = target;
        }

        if let Some(until) = hold_until {
            if Instant::now() < until {
                // Resets the idle timer once (not ES_CONTINUOUS): each poll
                // keeps the computer up for another idle period.
                unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED) };
            } else {
                hold_until = None;
            }
        }

        if unsafe { WaitForSingleObject(timer, POLL.as_millis() as u32) } == WAIT_OBJECT_0 {
            info!("wake timer fired");
            unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED) };
            hold_until = Some(Instant::now() + HOLD_AFTER_WAKE);
            armed = None;
            agent.wake_scheduler();
        }
    }
}

/// Arm `timer` for `at`, with wake from sleep. `Ok(false)` if the computer
/// doesn't support waking from a timer (the timer still fires when awake).
fn arm(timer: HANDLE, at: DateTime<Utc>) -> windows::core::Result<bool> {
    let due = to_filetime(at);
    unsafe {
        // Success with ERROR_NOT_SUPPORTED means "no wake": clear any stale value.
        SetLastError(WIN32_ERROR(0));
        SetWaitableTimer(timer, &due, 0, None, None, true)?;
        Ok(GetLastError() != ERROR_NOT_SUPPORTED)
    }
}

/// Absolute time as a FILETIME value (100 ns ticks since 1601-01-01 UTC).
fn to_filetime(t: DateTime<Utc>) -> i64 {
    const UNIX_EPOCH_AS_FILETIME: i64 = 116_444_736_000_000_000;
    t.timestamp() * 10_000_000 + (t.timestamp_subsec_nanos() / 100) as i64 + UNIX_EPOCH_AS_FILETIME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_conversion() {
        let t = "1970-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(to_filetime(t), 116_444_736_000_000_000);
        let t = "2026-03-10T02:00:00.5Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(to_filetime(t) - to_filetime(t - chrono::Duration::milliseconds(500)), 5_000_000);
    }
}
