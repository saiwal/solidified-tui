//! `config.toml` (handoff §13). Every key is optional; a missing file means defaults.
//!
//! ```toml
//! [notifications]
//! desktop = true             # show desktop notifications at all
//! hub = true                 # ...for new hub notifications (comments, likes, mentions)
//! outbox_failures = true     # ...when a queued post/reply/like fails for good
//! quiet_hours = "22:00-07:00"  # local time; alerts are recorded but not shown
//! max_individual = 3         # more new alerts than this at once become one summary
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::NaiveTime;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub notifications: NotifyConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub desktop: bool,
    pub hub: bool,
    pub outbox_failures: bool,
    pub quiet_hours: Option<String>,
    pub max_individual: usize,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            desktop: true,
            hub: true,
            outbox_failures: true,
            quiet_hours: None,
            max_individual: 3,
        }
    }
}

impl NotifyConfig {
    /// Whether `now` (local time) falls in the quiet hours. Windows may wrap midnight.
    pub fn is_quiet(&self, now: NaiveTime) -> bool {
        match self.quiet_hours.as_deref().map(parse_window) {
            Some(Ok((from, to))) if from <= to => now >= from && now < to,
            Some(Ok((from, to))) => now >= from || now < to,
            _ => false,
        }
    }
}

fn parse_window(s: &str) -> Result<(NaiveTime, NaiveTime)> {
    let (a, b) = s
        .split_once('-')
        .with_context(|| format!("quiet_hours {s:?}: expected \"HH:MM-HH:MM\""))?;
    let t = |x: &str| {
        NaiveTime::parse_from_str(x.trim(), "%H:%M")
            .with_context(|| format!("quiet_hours {s:?}: bad time {x:?}"))
    };
    Ok((t(a)?, t(b)?))
}

/// `$UTSUKTA_CONFIG`, else `config.toml` in `$UTSUKTA_DATA_DIR` when that is set
/// (keeps test setups self-contained), else the platform config dir.
pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("UTSUKTA_CONFIG") {
        return Some(p.into());
    }
    if let Some(d) = std::env::var_os("UTSUKTA_DATA_DIR") {
        return Some(PathBuf::from(d).join("config.toml"));
    }
    directories::ProjectDirs::from("", "", "utsukta").map(|p| p.config_dir().join("config.toml"))
}

/// Loads and validates the config. Errors name the file, so a typo fails loudly
/// instead of silently falling back to defaults.
pub fn load(path: Option<&Path>) -> Result<Config> {
    let Some(path) = path else {
        return Ok(Config::default());
    };
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let cfg: Config =
        toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
    if let Some(q) = &cfg.notifications.quiet_hours {
        parse_window(q).with_context(|| format!("invalid {}", path.display()))?;
    }
    if cfg.notifications.max_individual == 0 {
        bail!(
            "invalid {}: notifications.max_individual must be at least 1",
            path.display()
        );
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> NaiveTime {
        NaiveTime::parse_from_str(s, "%H:%M").unwrap()
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        let c = NotifyConfig {
            quiet_hours: Some("22:00-07:00".into()),
            ..Default::default()
        };
        assert!(c.is_quiet(t("23:30")) && c.is_quiet(t("00:00")) && c.is_quiet(t("06:59")));
        assert!(!c.is_quiet(t("07:00")) && !c.is_quiet(t("12:00")) && !c.is_quiet(t("21:59")));
        let day = NotifyConfig {
            quiet_hours: Some("13:00-14:00".into()),
            ..Default::default()
        };
        assert!(day.is_quiet(t("13:30")) && !day.is_quiet(t("14:00")));
        assert!(!NotifyConfig::default().is_quiet(t("03:00")));
    }

    #[test]
    fn load_defaults_and_rejects_mistakes() {
        let dir = std::env::temp_dir().join(format!("utsukta-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.toml");
        assert!(
            load(Some(&p)).unwrap().notifications.desktop,
            "missing file = defaults"
        );

        std::fs::write(
            &p,
            "[notifications]\ndesktop = false\nquiet_hours = \"22:00-07:00\"\n",
        )
        .unwrap();
        let c = load(Some(&p)).unwrap();
        assert!(!c.notifications.desktop && c.notifications.hub);

        for bad in [
            "[notifications]\ndesktp = false\n",
            "[notifications]\nquiet_hours = \"late\"\n",
            "[notifications]\nmax_individual = 0\n",
        ] {
            std::fs::write(&p, bad).unwrap();
            assert!(load(Some(&p)).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
