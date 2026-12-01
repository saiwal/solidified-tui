//! Colour themes (handoff §11): the web SPA's palettes, generated into
//! `themes.toml` by `scripts/gen-themes.py`, plus user palette files of the
//! same shape. `terminal` (the default) uses no colours, only the terminal's own.

use std::collections::BTreeMap;
use std::path::Path;

use ratatui_core::style::{Color, Modifier, Style};
use serde::Deserialize;

use crate::layout::Styles;

const BUILTIN: &str = include_str!("../themes.toml");

/// How many colours the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    TrueColor,
    Ansi256,
    /// `NO_COLOR` or `color = "none"`: modifiers (bold, underline…) only.
    None,
}

impl ColorMode {
    /// From the environment: `NO_COLOR` (any non-empty value) wins, then
    /// `COLORTERM=truecolor|24bit`, else 256 colours.
    pub fn detect() -> Self {
        let env = |k| std::env::var(k).unwrap_or_default();
        if !env("NO_COLOR").is_empty() {
            ColorMode::None
        } else if matches!(env("COLORTERM").as_str(), "truecolor" | "24bit") {
            ColorMode::TrueColor
        } else {
            ColorMode::Ansi256
        }
    }
}

/// One palette: the SPA's `--color-*` variables.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Palette {
    pub name: String,
    pub dark: bool,
    pub base: String,
    pub surface: String,
    pub elevated: String,
    pub overlay: String,
    pub txt: String,
    pub muted: String,
    pub subtle: String,
    pub rim: String,
    pub rim_strong: String,
    pub accent: String,
    pub accent_muted: String,
    pub accent_txt: String,
    pub accent_fg: String,
    pub danger: String,
    pub danger_muted: String,
    pub danger_txt: String,
    pub danger_fg: String,
    pub success: String,
    pub success_muted: String,
    pub success_txt: String,
    pub success_fg: String,
    pub warning: String,
    pub warning_muted: String,
    pub warning_txt: String,
    pub warning_fg: String,
}

/// Built-in theme ids, in the SPA's order.
pub fn builtin_names() -> Vec<String> {
    let mut names = vec!["terminal".to_owned()];
    // BTreeMap would sort; keep file order by scanning the table headers.
    names.extend(
        BUILTIN
            .lines()
            .filter_map(|l| l.strip_prefix("[\"")?.strip_suffix("\"]"))
            .map(str::to_owned),
    );
    names
}

fn builtin(id: &str) -> Option<Palette> {
    static ALL: std::sync::OnceLock<BTreeMap<String, Palette>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| toml::from_str(BUILTIN).expect("themes.toml is generated and valid"))
        .get(id)
        .cloned()
}

/// The UI's styles for one theme and colour mode.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub id: String,
    pub name: String,
    /// The palette, unless this is `terminal`.
    pub palette: Option<Palette>,
    pub mode: ColorMode,
    /// Whole-screen background and default text.
    pub base: Style,
    pub border: Style,
    pub border_focus: Style,
    pub title: Style,
    /// Selected list row.
    pub selected: Style,
    /// A soft background for the selected item in a list of posts (the web's
    /// `bg-elevated`); no background in the terminal theme.
    pub raised: Style,
    /// Separators, section rules and thread guides (the web's `rim`).
    pub rule: Style,
    pub muted: Style,
    pub accent: Style,
    pub danger: Style,
    pub success: Style,
    pub warning: Style,
    /// Laid over the page under a modal or popup (the web's backdrop): one
    /// faint colour, flat background, no emphasis.
    pub backdrop: Style,
    /// Post body styles.
    pub body: Styles,
    /// Colours for decorative frames (LCARS pills): accent first.
    pub frame: Vec<Color>,
    /// Text drawn on top of `frame` colours.
    pub frame_fg: Color,
}

impl Theme {
    /// `id` is a built-in, or a `<id>.toml` palette in `user_dir` (which wins).
    pub fn load(id: &str, user_dir: Option<&Path>, mode: ColorMode) -> Result<Self, String> {
        if id == "terminal" {
            return Ok(Self::terminal(mode));
        }
        let user = user_dir.map(|d| d.join(format!("{id}.toml")));
        let palette = match user.as_deref().filter(|p| p.exists()) {
            Some(p) => {
                let text =
                    std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
                toml::from_str::<Palette>(&text).map_err(|e| format!("{}: {e}", p.display()))?
            }
            None => builtin(id).ok_or_else(|| {
                format!(
                    "unknown theme {id:?}; available: {}",
                    builtin_names().join(", ")
                )
            })?,
        };
        Self::from_palette(id, palette, mode)
    }

    /// No colours at all: the terminal's own scheme, modifiers for emphasis.
    pub fn terminal(mode: ColorMode) -> Self {
        let r = Style::new();
        Self {
            id: "terminal".into(),
            name: "Terminal".into(),
            palette: None,
            mode,
            base: r,
            border: r,
            border_focus: Style::new().add_modifier(Modifier::BOLD),
            title: Style::new().add_modifier(Modifier::BOLD),
            selected: Style::new().add_modifier(Modifier::REVERSED),
            raised: r,
            rule: Style::new().add_modifier(Modifier::DIM),
            muted: Style::new().add_modifier(Modifier::DIM),
            accent: Style::new().add_modifier(Modifier::BOLD),
            danger: Style::new().add_modifier(Modifier::BOLD),
            success: r,
            warning: Style::new().add_modifier(Modifier::BOLD),
            // The terminal's own dark grey; with NO_COLOR only the modifiers.
            backdrop: flat(match mode {
                ColorMode::None => Style::new(),
                _ => Style::new().fg(Color::DarkGray).bg(Color::Reset),
            }),
            body: Styles::default(),
            frame: vec![Color::Reset],
            frame_fg: Color::Reset,
        }
    }

    fn from_palette(id: &str, p: Palette, mode: ColorMode) -> Result<Self, String> {
        if mode == ColorMode::None {
            let mut t = Self::terminal(mode);
            t.id = id.into();
            t.name = p.name.clone();
            t.palette = Some(p);
            return Ok(t);
        }
        let c = |hex: &str| -> Result<Color, String> {
            let (r, g, b) =
                parse_hex(hex).ok_or_else(|| format!("theme {id}: bad colour {hex:?}"))?;
            Ok(match mode {
                ColorMode::TrueColor => Color::Rgb(r, g, b),
                _ => Color::Indexed(nearest_256(r, g, b)),
            })
        };
        let (base_bg, txt) = (c(&p.base)?, c(&p.txt)?);
        let fg = |hex: &str| c(hex).map(|x| Style::new().fg(x));
        let body = Styles {
            text: Style::new().fg(txt),
            link: fg(&p.accent_txt)?.add_modifier(Modifier::UNDERLINED),
            code: fg(&p.warning_txt)?.bg(c(&p.surface)?),
            quote: fg(&p.muted)?,
            heading: fg(&p.accent)?.add_modifier(Modifier::BOLD),
            mark: Style::new().fg(c(&p.warning_fg)?).bg(c(&p.warning)?),
            dim: fg(&p.subtle)?,
            media: fg(&p.accent)?.add_modifier(Modifier::BOLD),
            icons: &crate::icons::UNICODE,
        };
        Ok(Self {
            id: id.into(),
            name: p.name.clone(),
            mode,
            base: Style::new().fg(txt).bg(base_bg),
            border: fg(&p.rim_strong)?,
            border_focus: fg(&p.accent)?,
            title: fg(&p.accent)?.add_modifier(Modifier::BOLD),
            selected: Style::new().fg(c(&p.accent_fg)?).bg(c(&p.accent)?),
            raised: Style::new().bg(c(&p.elevated)?),
            rule: fg(&p.rim_strong)?,
            muted: fg(&p.muted)?,
            accent: fg(&p.accent)?,
            danger: fg(&p.danger)?.add_modifier(Modifier::BOLD),
            success: fg(&p.success)?,
            warning: fg(&p.warning)?,
            backdrop: flat(Style::new().fg(c(&p.rim_strong)?).bg(base_bg)),
            body,
            // LCARS order for Stardate: orange, peach, lavender, violet, tan.
            frame: vec![
                c(&p.accent)?,
                c(&p.accent_txt)?,
                c(&p.muted)?,
                c(&p.subtle)?,
                c(&p.warning)?,
            ],
            frame_fg: c(&p.accent_fg)?,
            palette: Some(p),
        })
    }
}

/// `s` faint with every emphasis removed, so nothing under it stands out.
fn flat(s: Style) -> Style {
    s.add_modifier(Modifier::DIM).remove_modifier(
        Modifier::BOLD | Modifier::REVERSED | Modifier::UNDERLINED | Modifier::ITALIC,
    )
}

fn parse_hex(s: &str) -> Option<(u8, u8, u8)> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// Nearest xterm-256 colour: the 6×6×6 cube or the 24-step grey ramp.
pub fn nearest_256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let idx = |v: u8| {
        LEVELS
            .iter()
            .enumerate()
            .min_by_key(|(_, l)| (i32::from(**l) - i32::from(v)).abs())
            .map(|(i, _)| i)
            .unwrap_or(0)
    };
    let (ri, gi, bi) = (idx(r), idx(g), idx(b));
    let cube = (LEVELS[ri], LEVELS[gi], LEVELS[bi]);
    let grey_i = ((i32::from(r) + i32::from(g) + i32::from(b)) / 3 - 8).clamp(0, 230) / 10;
    let grey = (8 + grey_i * 10) as u8;
    let d = |(x, y, z): (u8, u8, u8)| {
        let sq = |a: u8, b: u8| (i32::from(a) - i32::from(b)).pow(2);
        sq(x, r) + sq(y, g) + sq(z, b)
    };
    if d((grey, grey, grey)) < d(cube) {
        232 + grey_i as u8
    } else {
        16 + 36 * ri as u8 + 6 * gi as u8 + bi as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_loads_in_every_mode() {
        let names = builtin_names();
        assert_eq!(names.len(), 27, "terminal + 25 SPA schemes + stardate");
        assert_eq!(names[0], "terminal");
        assert!(names.iter().any(|n| n == "stardate") && names.iter().any(|n| n == "nord"));
        for n in &names {
            for mode in [ColorMode::TrueColor, ColorMode::Ansi256, ColorMode::None] {
                Theme::load(n, None, mode).unwrap_or_else(|e| panic!("{n}: {e}"));
            }
        }
        assert!(Theme::load("nope", None, ColorMode::TrueColor).is_err());
    }

    #[test]
    fn modes_map_colours() {
        let t = Theme::load("stardate", None, ColorMode::TrueColor).unwrap();
        assert_eq!(
            t.frame[0],
            Color::Rgb(0xff, 0x99, 0x00),
            "LCARS orange first"
        );
        assert_eq!(t.base.bg, Some(Color::Rgb(0, 0, 0)));
        let t = Theme::load("stardate", None, ColorMode::Ansi256).unwrap();
        assert_eq!(t.frame[0], Color::Indexed(208)); // #ff9900 → #ff8700, the nearest xterm orange
        let t = Theme::load("stardate", None, ColorMode::None).unwrap();
        assert_eq!(t.base, Style::new(), "NO_COLOR: no colours anywhere");
        assert!(t.body.link.fg.is_none());
        assert_eq!(nearest_256(0, 0, 0), 16);
        assert_eq!(nearest_256(255, 255, 255), 231);
        assert_eq!(nearest_256(128, 128, 128), 244);
    }

    #[test]
    fn user_palette_overrides_and_validates() {
        let dir = std::env::temp_dir().join(format!("solidified-tui-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let nord: BTreeMap<String, Palette> = toml::from_str(BUILTIN).unwrap();
        let mut p = nord["nord"].clone();
        p.name = "My Nord".into();
        let text = format!(
            "name = \"{}\"\ndark = true\n{}",
            p.name,
            BUILTIN
                .split("[\"nord\"]")
                .nth(1)
                .unwrap()
                .lines()
                .skip(3)
                .take_while(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        );
        std::fs::write(dir.join("mine.toml"), text).unwrap();
        assert_eq!(
            Theme::load("mine", Some(&dir), ColorMode::TrueColor)
                .unwrap()
                .name,
            "My Nord"
        );
        std::fs::write(dir.join("bad.toml"), "name = \"x\"\n").unwrap();
        assert!(Theme::load("bad", Some(&dir), ColorMode::TrueColor).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
