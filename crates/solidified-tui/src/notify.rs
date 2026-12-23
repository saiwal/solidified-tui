//! Desktop notifications (handoff §10, SYNC-DESIGN A4).
//!
//! The daemon decides *what* to alert (`plan`, pure) and shows it (`show`,
//! blocking: call via `spawn_blocking`; zbus's blocking API panics on an async task).
//!
//! Limitation: clicking an alert doesn't open the TUI. That needs D-Bus actions
//! (Linux only, a listener per alert) and has no portable equivalent; not done yet.

use chrono::NaiveTime;

use crate::config::NotifyConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub summary: String,
    pub body: String,
}

/// What to show for a batch of new alerts: nothing in quiet hours or when
/// disabled, each one up to `max_individual`, otherwise one summary.
/// The caller marks the whole batch notified either way, so nothing repeats.
pub fn plan(cfg: &NotifyConfig, alerts: &[Alert], now: NaiveTime) -> Vec<Alert> {
    if !cfg.desktop || alerts.is_empty() || cfg.is_quiet(now) {
        return Vec::new();
    }
    if alerts.len() <= cfg.max_individual {
        return alerts.to_vec();
    }
    let mut body: Vec<String> = alerts
        .iter()
        .take(3)
        .map(|a| format!("{}: {}", a.summary, a.body))
        .collect();
    if alerts.len() > 3 {
        body.push(format!("and {} more", alerts.len() - 3));
    }
    vec![Alert {
        summary: format!("{} new notifications", alerts.len()),
        body: body.join("\n"),
    }]
}

/// Shows one alert. Blocking.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn show(alert: &Alert) -> Result<(), String> {
    use std::collections::HashMap;
    // org.freedesktop.Notifications.Notify (Desktop Notifications spec 1.2).
    let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "solidified-tui",
            0u32,
            "",
            alert.summary.as_str(),
            alert.body.as_str(),
            Vec::<&str>::new(),
            HashMap::<&str, zbus::zvariant::Value>::new(),
            -1i32,
        ),
    )
    .map(drop)
    .map_err(|e| e.to_string())
}

/// Shows one alert. Blocking.
#[cfg(any(target_os = "macos", windows))]
pub fn show(alert: &Alert) -> Result<(), String> {
    notify_rust::Notification::new()
        .appname("solidified-tui")
        .summary(&alert.summary)
        .body(&alert.body)
        .show()
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Who would show alerts here, without showing one. Blocking.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn probe() -> Result<String, String> {
    let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "GetServerInformation",
            &(),
        )
        .map_err(|e| e.to_string())?;
    let (name, _vendor, version, _spec): (String, String, String, String) =
        reply.body().deserialize().map_err(|e| e.to_string())?;
    Ok(format!("{name} {version}"))
}

/// Who would show alerts here; these systems offer no check.
#[cfg(any(target_os = "macos", windows))]
pub fn probe() -> Result<String, String> {
    Ok("the system's own (not tested)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(n: usize) -> Vec<Alert> {
        (0..n)
            .map(|i| Alert {
                summary: format!("Friend {i}"),
                body: "commented on your post".into(),
            })
            .collect()
    }

    #[test]
    fn plan_coalesces_and_respects_quiet_hours_and_switches() {
        let noon = NaiveTime::from_hms_opt(12, 0, 0).unwrap();
        let cfg = NotifyConfig::default();
        assert_eq!(plan(&cfg, &a(3), noon).len(), 3);
        let many = plan(&cfg, &a(5), noon);
        assert_eq!(many.len(), 1);
        assert_eq!(many[0].summary, "5 new notifications");
        assert!(many[0].body.ends_with("and 2 more"));

        let quiet = NotifyConfig {
            quiet_hours: Some("11:00-13:00".into()),
            ..Default::default()
        };
        assert!(plan(&quiet, &a(1), noon).is_empty());
        let off = NotifyConfig {
            desktop: false,
            ..Default::default()
        };
        assert!(plan(&off, &a(1), noon).is_empty());
    }
}
