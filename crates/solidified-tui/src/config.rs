//! `config.toml` (handoff §13). Every key is optional; a missing file means defaults.
//! Key bindings live in `keybinds.toml` beside it (`tui/keymap.rs`).
//!
//! ```toml
//! [notifications]
//! desktop = true             # show desktop notifications at all
//! hub = true                 # ...for new hub notifications (comments, likes, mentions)
//! outbox_failures = true     # ...when a queued post/reply/like fails for good
//! matrix = true              # ...for Matrix messages your push rules notify on (`mx login`)
//! quiet_hours = "22:00-07:00"  # local time; alerts are recorded but not shown
//! max_individual = 3         # more new alerts than this at once become one summary
//!
//! [ui]
//! theme = "terminal"         # or a web theme: nord, dracula, stardate… (`solidified-tui themes`),
//!                            # or <name> for <config dir>/themes/<name>.toml
//! color = "auto"             # auto | truecolor | 256 | none   (NO_COLOR always wins)
//! images = true              # inline images (the daemon caches them; Kitty/Sixel/iTerm2/halfblocks)
//! sort = "activity"          # feed order: activity | newest | replies | likes (␣ u s cycles)
//! view = "cards"             # feed look: cards (the web's default) | list (list + preview; ␣ u v switches)
//! icons = "unicode"          # unicode | nerd (needs a Nerd Font) | text (words and ASCII)
//!
//! [[files]]                  # one table per synced folder (WebDAV, SYNC-DESIGN Part B)
//! local = "~/Hubzilla"       # created on the first sync if missing
//! remote = ""                # folder in the channel's cloud; "" = all of it
//! account = "alice"          # channel or channel@host; optional with one account
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::NaiveTime;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub notifications: NotifyConfig,
    pub ui: UiConfig,
    pub files: Vec<FilesConfig>,
}

/// One synced folder.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesConfig {
    pub local: String,
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub account: Option<String>,
}

impl FilesConfig {
    /// `local` with a leading `~` expanded.
    pub fn local_path(&self) -> PathBuf {
        match self
            .local
            .strip_prefix("~/")
            .or((self.local == "~").then_some(""))
        {
            Some(rest) => directories::BaseDirs::new()
                .map(|b| b.home_dir().join(rest))
                .unwrap_or_else(|| PathBuf::from(&self.local)),
            None => PathBuf::from(&self.local),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub theme: String,
    /// Ignored: the LCARS frame was removed. Still accepted so old configs load.
    #[serde(rename = "frame")]
    pub _frame: Option<String>,
    pub color: ColorSetting,
    pub images: bool,
    pub sort: SortSetting,
    pub view: FeedView,
    pub icons: IconSetting,
}

/// `[ui] icons`: the set the app's own icons come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IconSetting {
    #[default]
    Unicode,
    Nerd,
    Text,
}

impl IconSetting {
    pub fn icons(self) -> &'static solidified_render::Icons {
        use solidified_render::icons;
        match self {
            IconSetting::Unicode => &icons::UNICODE,
            IconSetting::Nerd => &icons::NERD,
            IconSetting::Text => &icons::TEXT,
        }
    }
}

/// How the feed shows posts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeedView {
    /// Whole posts, one card each (the web's "feed" view).
    #[default]
    Cards,
    /// Compact rows with the selected post beside them.
    List,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "terminal".into(),
            _frame: None,
            color: ColorSetting::Auto,
            images: true,
            sort: SortSetting::Activity,
            view: FeedView::Cards,
            icons: IconSetting::Unicode,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub enum ColorSetting {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "truecolor")]
    TrueColor,
    #[serde(rename = "256")]
    Ansi256,
    #[serde(rename = "none")]
    None,
}

impl ColorSetting {
    /// `NO_COLOR` wins over any setting (handoff §11).
    pub fn mode(self) -> solidified_render::ColorMode {
        use solidified_render::ColorMode;
        let detected = ColorMode::detect();
        match self {
            _ if detected == ColorMode::None => ColorMode::None,
            ColorSetting::Auto => detected,
            ColorSetting::TrueColor => ColorMode::TrueColor,
            ColorSetting::Ansi256 => ColorMode::Ansi256,
            ColorSetting::None => ColorMode::None,
        }
    }
}

/// `[ui] sort`; a typo fails loudly with the valid names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortSetting {
    #[default]
    Activity,
    Newest,
    Replies,
    Likes,
}

impl SortSetting {
    pub fn sort(self) -> solidified_store::Sort {
        use solidified_store::Sort;
        match self {
            SortSetting::Activity => Sort::Activity,
            SortSetting::Newest => Sort::Newest,
            SortSetting::Replies => Sort::Replies,
            SortSetting::Likes => Sort::Likes,
        }
    }
}

/// `<config dir>/themes`, where user palette files live.
pub fn themes_dir() -> Option<PathBuf> {
    path().and_then(|p| p.parent().map(|d| d.join("themes")))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub desktop: bool,
    pub hub: bool,
    pub outbox_failures: bool,
    pub matrix: bool,
    pub quiet_hours: Option<String>,
    pub max_individual: usize,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            desktop: true,
            hub: true,
            outbox_failures: true,
            matrix: true,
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

/// `$SOLIDIFIED_TUI_CONFIG`, else `config.toml` in `$SOLIDIFIED_TUI_DATA_DIR` when that is set
/// (keeps test setups self-contained), else the platform config dir.
pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SOLIDIFIED_TUI_CONFIG") {
        return Some(p.into());
    }
    if let Some(d) = std::env::var_os("SOLIDIFIED_TUI_DATA_DIR") {
        return Some(PathBuf::from(d).join("config.toml"));
    }
    directories::ProjectDirs::from("", "", "solidified-tui")
        .map(|p| p.config_dir().join("config.toml"))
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
    let mut seen = std::collections::HashSet::new();
    for f in &cfg.files {
        let p = f.local_path();
        if f.local.trim().is_empty() || !p.is_absolute() {
            bail!(
                "invalid {}: [[files]] local must be an absolute path or start with ~/ (got {:?})",
                path.display(),
                f.local
            );
        }
        // Nested or duplicate roots would sync the same files twice.
        for other in &seen {
            let o: &PathBuf = other;
            if p.starts_with(o) || o.starts_with(&p) {
                bail!(
                    "invalid {}: [[files]] folders {} and {} overlap",
                    path.display(),
                    o.display(),
                    p.display()
                );
            }
        }
        seen.insert(p);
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
        let dir = std::env::temp_dir().join(format!("solidified-tui-cfg-{}", std::process::id()));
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
        assert_eq!(c.ui.theme, "terminal");
        assert_eq!(c.ui.icons, IconSetting::Unicode);

        std::fs::write(&p, "[ui]\nicons = \"nerd\"\n").unwrap();
        assert_eq!(load(Some(&p)).unwrap().ui.icons, IconSetting::Nerd);

        std::fs::write(
            &p,
            "[ui]\ntheme = \"stardate\"\nframe = \"lcars\"\ncolor = \"256\"\n",
        )
        .unwrap();
        let c = load(Some(&p)).unwrap();
        assert_eq!(
            c.ui.color,
            ColorSetting::Ansi256,
            "old `frame` key still loads"
        );

        for bad in [
            "[notifications]\ndesktp = false\n",
            "[notifications]\nquiet_hours = \"late\"\n",
            "[notifications]\nmax_individual = 0\n",
            "[ui]\nsort = \"hot\"\n",
            "[ui]\nicons = \"emoji\"\n",
            "[[files]]\nlocal = \"relative/dir\"\n",
            "[[files]]\nlocal = \"/a/b\"\n[[files]]\nlocal = \"/a/b/c\"\n",
            "[[files]]\nlocal = \"/a\"\nlocl = \"x\"\n",
            "[ui]\ncolor = \"16\"\n",
        ] {
            std::fs::write(&p, bad).unwrap();
            assert!(load(Some(&p)).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
