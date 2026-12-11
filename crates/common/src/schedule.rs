//! Backup schedule definitions and slot arithmetic.
//!
//! Daily/weekly schedules have fixed *slots* (e.g. every day at 02:00). The
//! service remembers the last slot it handled; when the most recent slot is
//! newer than that, the slot is due. If the slot was missed by more than
//! [`MISSED_GRACE_MINUTES`] (machine off/asleep), it is only run when
//! `run_missed` is enabled. Interval schedules are relative to the last run.

use chrono::{DateTime, Datelike, Duration, Local, NaiveTime, TimeZone, Weekday};
use serde::{Deserialize, Serialize};

/// A slot that is at most this old counts as "on time".
pub const MISSED_GRACE_MINUTES: i64 = 10;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Schedule {
    pub enabled: bool,
    pub kind: ScheduleKind,
    /// Time of day `HH:MM` (local time) for daily/weekly schedules.
    pub time: String,
    /// Days for the weekly schedule (`mon`..`sun`).
    pub days: Vec<String>,
    /// Hours between runs for the interval schedule.
    pub interval_hours: u32,
    /// Run a backup soon after startup if a scheduled run was missed.
    pub run_missed: bool,
    /// Try a failed scheduled backup again.
    pub retry_failed: bool,
    /// How many times to try again after a failed scheduled backup.
    pub retry_attempts: u32,
    /// Minutes before the first retry; each further retry waits twice as long.
    pub retry_delay_minutes: u32,
    /// Wake the computer from sleep for scheduled backups and retries.
    pub wake_to_run: bool,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            enabled: true,
            kind: ScheduleKind::Daily,
            time: "02:00".into(),
            days: vec!["mon".into(), "tue".into(), "wed".into(), "thu".into(), "fri".into()],
            interval_hours: 6,
            run_missed: true,
            retry_failed: true,
            retry_attempts: 3,
            retry_delay_minutes: 15,
            wake_to_run: false,
        }
    }
}

/// Longest wait before a retry, however the delay doubles.
pub const MAX_RETRY_DELAY_MINUTES: i64 = 24 * 60;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleKind {
    #[default]
    Daily,
    Weekly,
    Interval,
}

pub const WEEKDAYS: [(&str, Weekday); 7] = [
    ("mon", Weekday::Mon),
    ("tue", Weekday::Tue),
    ("wed", Weekday::Wed),
    ("thu", Weekday::Thu),
    ("fri", Weekday::Fri),
    ("sat", Weekday::Sat),
    ("sun", Weekday::Sun),
];

pub fn parse_weekday(s: &str) -> Option<Weekday> {
    let s = s.trim().to_ascii_lowercase();
    WEEKDAYS.iter().find(|(n, _)| s.starts_with(n)).map(|(_, d)| *d)
}

impl Schedule {
    pub fn time_of_day(&self) -> NaiveTime {
        NaiveTime::parse_from_str(self.time.trim(), "%H:%M")
            .unwrap_or_else(|_| NaiveTime::from_hms_opt(2, 0, 0).unwrap())
    }

    fn day_matches(&self, day: Weekday) -> bool {
        match self.kind {
            ScheduleKind::Daily => true,
            ScheduleKind::Weekly => self.days.iter().filter_map(|d| parse_weekday(d)).any(|d| d == day),
            ScheduleKind::Interval => true,
        }
    }

    fn slot_on(&self, date: chrono::NaiveDate) -> Option<DateTime<Local>> {
        let naive = date.and_time(self.time_of_day());
        // DST gaps: `earliest` picks the first valid instant, `None` skips the slot.
        Local.from_local_datetime(&naive).earliest()
    }

    /// Latest fixed slot `<= now` (daily/weekly only), looking back up to 8 days.
    pub fn last_slot(&self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        if self.kind == ScheduleKind::Interval {
            return None;
        }
        let today = now.date_naive();
        for back in 0..8 {
            let date = today - Duration::days(back);
            if !self.day_matches(date.weekday()) {
                continue;
            }
            if let Some(slot) = self.slot_on(date) {
                if slot <= now {
                    return Some(slot);
                }
            }
        }
        None
    }

    /// Next fixed slot `> now` (daily/weekly only).
    pub fn next_slot(&self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        if self.kind == ScheduleKind::Interval {
            return None;
        }
        let today = now.date_naive();
        for ahead in 0..8 {
            let date = today + Duration::days(ahead);
            if !self.day_matches(date.weekday()) {
                continue;
            }
            if let Some(slot) = self.slot_on(date) {
                if slot > now {
                    return Some(slot);
                }
            }
        }
        None
    }

    /// Wait before retry number `attempt` (1-based) of a failed scheduled
    /// backup: the base delay, doubled for each earlier retry. `None` when
    /// retries are off or used up.
    pub fn retry_delay(&self, attempt: u32) -> Option<Duration> {
        if !self.enabled || !self.retry_failed || attempt == 0 || attempt > self.retry_attempts {
            return None;
        }
        let base = self.retry_delay_minutes.max(1) as i64;
        let minutes = base.saturating_mul(1i64 << (attempt - 1).min(20)).min(MAX_RETRY_DELAY_MINUTES);
        Some(Duration::minutes(minutes))
    }

    /// When the next backup is expected, for display purposes.
    ///
    /// `last_run_start` is the start of the most recent backup (any trigger).
    pub fn next_run(
        &self,
        now: DateTime<Local>,
        last_run_start: Option<DateTime<Local>>,
    ) -> Option<DateTime<Local>> {
        if !self.enabled {
            return None;
        }
        match self.kind {
            ScheduleKind::Interval => {
                let hours = self.interval_hours.max(1) as i64;
                Some(match last_run_start {
                    Some(last) => (last + Duration::hours(hours)).max(now),
                    None => now,
                })
            }
            _ => self.next_slot(now),
        }
    }
}

/// Decision of the scheduler for one tick.
#[derive(Debug, Clone, PartialEq)]
pub enum Due {
    /// Nothing to do.
    No,
    /// Run a backup now. `slot` is the slot being served (record it as handled).
    Run { slot: Option<DateTime<Local>>, catch_up: bool },
    /// A slot was missed and `run_missed` is off: mark it handled without running.
    Skip { slot: DateTime<Local> },
}

/// Decide whether a scheduled backup is due.
///
/// * `last_handled_slot`: last fixed slot that was run or skipped (daily/weekly).
///   `None` on a fresh install: the current slot is then *not* run
///   retroactively; instead it is marked as handled.
/// * `last_run_start`: start of the most recent backup (interval schedule).
pub fn due(
    sched: &Schedule,
    now: DateTime<Local>,
    last_handled_slot: Option<DateTime<Local>>,
    last_run_start: Option<DateTime<Local>>,
) -> Due {
    if !sched.enabled {
        return Due::No;
    }
    match sched.kind {
        ScheduleKind::Interval => {
            let hours = sched.interval_hours.max(1) as i64;
            match last_run_start {
                None => Due::Run { slot: None, catch_up: false },
                Some(last) if now >= last + Duration::hours(hours) => {
                    let late = now - (last + Duration::hours(hours)) > Duration::minutes(MISSED_GRACE_MINUTES);
                    Due::Run { slot: None, catch_up: late }
                }
                Some(_) => Due::No,
            }
        }
        _ => {
            let Some(slot) = sched.last_slot(now) else {
                return Due::No;
            };
            match last_handled_slot {
                Some(handled) if handled >= slot => Due::No,
                None => Due::Skip { slot },
                Some(_) => {
                    let late = now - slot > Duration::minutes(MISSED_GRACE_MINUTES);
                    if !late {
                        Due::Run { slot: Some(slot), catch_up: false }
                    } else if sched.run_missed {
                        Due::Run { slot: Some(slot), catch_up: true }
                    } else {
                        Due::Skip { slot }
                    }
                }
            }
        }
    }
}

/// Human readable summary like "Daily at 02:00".
pub fn describe(sched: &Schedule) -> String {
    if !sched.enabled {
        return "Disabled".into();
    }
    match sched.kind {
        ScheduleKind::Daily => format!("Daily at {}", sched.time_of_day().format("%H:%M")),
        ScheduleKind::Weekly => {
            let days: Vec<String> = WEEKDAYS
                .iter()
                .filter(|(_, d)| sched.days.iter().filter_map(|x| parse_weekday(x)).any(|x| x == *d))
                .map(|(n, _)| {
                    let mut c = n.chars();
                    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
                })
                .collect();
            format!("{} at {}", days.join(", "), sched.time_of_day().format("%H:%M"))
        }
        ScheduleKind::Interval => format!("Every {} hour(s)", sched.interval_hours.max(1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).earliest().unwrap()
    }

    fn daily() -> Schedule {
        Schedule { kind: ScheduleKind::Daily, time: "02:00".into(), ..Default::default() }
    }

    #[test]
    fn daily_slots() {
        let s = daily();
        let now = at(2026, 3, 10, 1, 0);
        assert_eq!(s.last_slot(now), Some(at(2026, 3, 9, 2, 0)));
        assert_eq!(s.next_slot(now), Some(at(2026, 3, 10, 2, 0)));
    }

    #[test]
    fn fresh_install_skips_current_slot() {
        let s = daily();
        let now = at(2026, 3, 10, 9, 0);
        assert_eq!(due(&s, now, None, None), Due::Skip { slot: at(2026, 3, 10, 2, 0) });
    }

    #[test]
    fn on_time_and_missed() {
        let s = daily();
        let handled = Some(at(2026, 3, 9, 2, 0));
        assert_eq!(
            due(&s, at(2026, 3, 10, 2, 1), handled, None),
            Due::Run { slot: Some(at(2026, 3, 10, 2, 0)), catch_up: false }
        );
        assert_eq!(
            due(&s, at(2026, 3, 10, 8, 0), handled, None),
            Due::Run { slot: Some(at(2026, 3, 10, 2, 0)), catch_up: true }
        );
        let no_missed = Schedule { run_missed: false, ..daily() };
        assert_eq!(
            due(&no_missed, at(2026, 3, 10, 8, 0), handled, None),
            Due::Skip { slot: at(2026, 3, 10, 2, 0) }
        );
        assert_eq!(due(&s, at(2026, 3, 10, 8, 0), Some(at(2026, 3, 10, 2, 0)), None), Due::No);
    }

    #[test]
    fn weekly() {
        // 2026-03-10 is a Tuesday.
        let s = Schedule {
            kind: ScheduleKind::Weekly,
            days: vec!["sat".into()],
            time: "23:30".into(),
            ..Default::default()
        };
        let now = at(2026, 3, 10, 12, 0);
        assert_eq!(s.last_slot(now), Some(at(2026, 3, 7, 23, 30)));
        assert_eq!(s.next_slot(now), Some(at(2026, 3, 14, 23, 30)));
        assert_eq!(describe(&s), "Sat at 23:30");
    }

    #[test]
    fn retry_delays_double() {
        let s = daily();
        assert_eq!(s.retry_delay(1), Some(Duration::minutes(15)));
        assert_eq!(s.retry_delay(2), Some(Duration::minutes(30)));
        assert_eq!(s.retry_delay(3), Some(Duration::minutes(60)));
        assert_eq!(s.retry_delay(4), None);
        assert_eq!(s.retry_delay(0), None);
        let off = Schedule { retry_failed: false, ..daily() };
        assert_eq!(off.retry_delay(1), None);
        let long = Schedule { retry_attempts: 30, retry_delay_minutes: 600, ..daily() };
        assert_eq!(long.retry_delay(30), Some(Duration::minutes(MAX_RETRY_DELAY_MINUTES)));
    }

    #[test]
    fn old_config_gets_retry_defaults() {
        let s: Schedule = toml::from_str("enabled = true\nkind = \"daily\"\ntime = \"03:00\"\n").unwrap();
        assert!(s.retry_failed && !s.wake_to_run);
        assert_eq!(s.retry_attempts, 3);
    }

    #[test]
    fn interval() {
        let s = Schedule { kind: ScheduleKind::Interval, interval_hours: 4, ..Default::default() };
        let now = at(2026, 3, 10, 12, 0);
        assert_eq!(due(&s, now, None, None), Due::Run { slot: None, catch_up: false });
        assert_eq!(due(&s, now, None, Some(at(2026, 3, 10, 9, 0))), Due::No);
        assert!(matches!(due(&s, now, None, Some(at(2026, 3, 10, 7, 0))), Due::Run { .. }));
        assert_eq!(s.next_run(now, Some(at(2026, 3, 10, 9, 0))), Some(at(2026, 3, 10, 13, 0)));
    }
}
