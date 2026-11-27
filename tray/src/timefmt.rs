//! Friendly time formatting.

use chrono::{DateTime, Datelike, Duration, Local};

/// "just now", "5 minutes ago", "in 3 hours", "yesterday", ...
pub fn relative(t: DateTime<Local>) -> String {
    relative_to(t, Local::now())
}

pub fn relative_to(t: DateTime<Local>, now: DateTime<Local>) -> String {
    let d = now - t;
    let future = d < Duration::zero();
    let a = if future { -d } else { d };
    let mins = a.num_minutes();
    let hours = a.num_hours();
    let days = (now.date_naive() - t.date_naive()).num_days();

    let plural = |n: i64, unit: &str| if n == 1 { format!("1 {unit}") } else { format!("{n} {unit}s") };
    let body = if a < Duration::seconds(60) {
        return if future { "in less than a minute".into() } else { "just now".into() };
    } else if mins < 60 {
        plural(mins, "minute")
    } else if hours < 24 && days.abs() <= 1 {
        plural(hours, "hour")
    } else if days == 1 {
        return "yesterday".into();
    } else if days == -1 {
        return "tomorrow".into();
    } else {
        plural(days.abs(), "day")
    };
    if future { format!("in {body}") } else { format!("{body} ago") }
}

/// "Today 14:05", "Yesterday 02:00", "Tomorrow 02:00", "Mon 3 Mar 02:00".
pub fn absolute(t: DateTime<Local>) -> String {
    let now = Local::now();
    let days = (t.date_naive() - now.date_naive()).num_days();
    let hm = t.format("%H:%M");
    match days {
        0 => format!("Today {hm}"),
        -1 => format!("Yesterday {hm}"),
        1 => format!("Tomorrow {hm}"),
        _ if t.year() == now.year() => t.format("%a %-d %b %H:%M").to_string(),
        _ => t.format("%-d %b %Y %H:%M").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn relative_strings() {
        let now = Local.with_ymd_and_hms(2026, 3, 10, 12, 0, 0).unwrap();
        assert_eq!(relative_to(now - Duration::seconds(10), now), "just now");
        assert_eq!(relative_to(now - Duration::minutes(5), now), "5 minutes ago");
        assert_eq!(relative_to(now - Duration::hours(3), now), "3 hours ago");
        assert_eq!(relative_to(now + Duration::hours(1), now), "in 1 hour");
        assert_eq!(relative_to(now - Duration::days(3), now), "3 days ago");
    }
}

/// "under a minute", "12 minutes", "1 hour 5 minutes".
pub fn human_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    let unit = |n: i64, u: &str| if n == 1 { format!("1 {u}") } else { format!("{n} {u}s") };
    match (h, m) {
        (0, 0) => "under a minute".into(),
        (0, m) => unit(m, "minute"),
        (h, 0) => unit(h, "hour"),
        (h, m) => format!("{} {}", unit(h, "hour"), unit(m, "minute")),
    }
}

/// 48211 -> "48,211"
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}
