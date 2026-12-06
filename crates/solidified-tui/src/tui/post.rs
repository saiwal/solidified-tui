//! Posts and comments laid out on the shared grid (`docs/TUI-DESIGN.md`):
//! selection gutter, avatar, content column at the measure. Feed cards, list
//! rows, the list preview and the thread window all use this.

use std::hash::{DefaultHasher, Hash, Hasher};

use chrono::{Datelike, NaiveDateTime, Utc};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use solidified_render::{Options, Rendered, Theme, render};
use solidified_store::ItemRow;

use super::App;
use super::widgets::AVATAR_W;

/// Selection gutter width (`▌` + space).
pub const GUTTER: u16 = 2;
/// Space between the avatar and the content column.
const AFTER_AVATAR: u16 = 2;
/// Longest line of body text, however wide the panel.
pub const MEASURE: u16 = 76;
/// Indent per reply level, and the deepest level drawn.
pub const LEVEL: u16 = 3;
pub const MAX_LEVEL: usize = 4;

/// Relative, short: `now`, `5m`, `3h`, `2d`, `24 Nov`, `24 Nov 2025`.
/// `ts` is the hub's UTC `YYYY-MM-DD HH:MM:SS`; anything else is shown as is.
pub fn when(ts: &str, now: NaiveDateTime) -> String {
    let Ok(t) = NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S") else {
        return ts.to_owned();
    };
    let secs = (now - t).num_seconds();
    match secs {
        s if s < 60 => "now".into(),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s if s < 7 * 86_400 => format!("{}d", s / 86_400),
        _ if t.year() == now.year() => t.format("%-d %b").to_string(),
        _ => t.format("%-d %b %Y").to_string(),
    }
}

/// Up to two initials: first letters of the first and last words.
pub fn initials(name: &str) -> String {
    // Words that start with a letter or digit: "(Hubzilla)", "⁂" and emoji don't count.
    let words: Vec<&str> = name
        .split_whitespace()
        .filter(|w| w.chars().next().is_some_and(char::is_alphanumeric))
        .collect();
    let first = |w: &str| w.chars().next().map(|c| c.to_uppercase().to_string());
    match words.as_slice() {
        [] => "?".into(),
        [one] => one.chars().take(2).collect::<String>().to_uppercase(),
        [a, .., b] => format!(
            "{}{}",
            first(a).unwrap_or_default(),
            first(b).unwrap_or_default()
        ),
    }
}

/// Repeat and dislike state from the hub's item JSON (`FormatsItems.php`
/// formatItem); likes have their own columns.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub struct Reactions {
    pub announce_count: u32,
    pub dislike_count: u32,
    pub viewer_repeated: bool,
    pub viewer_disliked: bool,
}

pub fn reactions(raw_json: &str) -> Reactions {
    serde_json::from_str(raw_json).unwrap_or_default()
}

/// The item's attachments (`attach` in the hub's item JSON,
/// `FormatsItems.php` normalizeAttach; the web's `AttachmentList.tsx`):
/// one line each under the body, numbered with the body's links so the link
/// keys open them.
pub fn add_attachments(
    out: &mut Rendered,
    raw_json: &str,
    styles: &solidified_render::Styles,
    width: u16,
) {
    #[derive(serde::Deserialize)]
    struct A {
        #[serde(default)]
        href: String,
        #[serde(default)]
        title: String,
        #[serde(default, rename = "type")]
        mime: String,
        #[serde(default)]
        length: serde_json::Value,
    }
    #[derive(serde::Deserialize)]
    struct Item {
        #[serde(default)]
        attach: Vec<A>,
    }
    let Ok(item) = serde_json::from_str::<Item>(raw_json) else {
        return;
    };
    let list: Vec<A> = item
        .attach
        .into_iter()
        .filter(|a| a.href.starts_with("https://") || a.href.starts_with("http://"))
        .collect();
    if list.is_empty() {
        return;
    }
    out.lines.push(Line::default());
    for a in list {
        let n = match out.links.iter().position(|l| *l == a.href) {
            Some(i) => i + 1,
            None => {
                out.links.push(a.href.clone());
                out.links.len()
            }
        };
        let icon = if a.mime.starts_with("image/") {
            styles.icons.image
        } else {
            styles.icons.attach
        };
        let name = if a.title.is_empty() {
            a.href.rsplit('/').next().unwrap_or("").to_owned()
        } else {
            a.title
        };
        let size = match &a.length {
            serde_json::Value::String(s) => s.parse::<u64>().ok(),
            v => v.as_u64(),
        }
        .filter(|n| *n > 0)
        .map(|n| match n {
            n if n < 1024 => format!(" · {n} B"),
            n if n < 1024 * 1024 => format!(" · {:.1} KB", n as f64 / 1024.0),
            n => format!(" · {:.1} MB", n as f64 / (1024.0 * 1024.0)),
        })
        .unwrap_or_default();
        let marker = format!(" [{n}]");
        let room = (width as usize).saturating_sub(icon.chars().count() + 1 + marker.len());
        let mut text = format!("{name}{size}");
        if text.chars().count() > room {
            text = text
                .chars()
                .take(room.saturating_sub(1))
                .collect::<String>()
                + "…";
        }
        out.lines.push(Line::from(vec![
            Span::styled(format!("{icon} {text}"), styles.media),
            Span::styled(marker, styles.dim),
        ]));
    }
}

/// The author's picture URL (`author.photo.src` in the hub's item JSON).
pub fn photo_of(raw_json: &str) -> Option<String> {
    crate::media::author_photo(raw_json)
        .filter(|src| src.starts_with("https://") || src.starts_with("http://"))
}

/// The initials block's style: a theme frame colour chosen by the name, so a
/// person keeps their colour; reversed in the terminal theme.
fn pill(t: &Theme, name: &str) -> Style {
    if t.palette.is_none() || t.frame.is_empty() {
        return Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
    }
    let mut h = DefaultHasher::new();
    name.hash(&mut h);
    let bg = t.frame[(h.finish() % t.frame.len() as u64) as usize];
    Style::new()
        .fg(t.frame_fg)
        .bg(bg)
        .add_modifier(Modifier::BOLD)
}

/// Lines to draw, and the avatars to put over them: (line, x, url).
#[derive(Default)]
pub struct Laid {
    pub lines: Vec<Line<'static>>,
    pub avatars: Vec<(usize, u16, String)>,
    /// Line of an entry where its rendered body starts (`App::entry`).
    pub body: usize,
}

impl Laid {
    pub fn append(&mut self, other: Laid) {
        let base = self.lines.len();
        self.avatars
            .extend(other.avatars.into_iter().map(|(l, x, u)| (base + l, x, u)));
        self.lines.extend(other.lines);
    }
}

/// How one entry is laid out.
pub struct Opts {
    /// Reply level (0 for posts and first-level comments).
    pub level: usize,
    /// Thread guides drawn in this entry's left margin (usually `level`).
    pub guides: usize,
    pub selected: bool,
    /// Cut the body after this many lines (`… more`).
    pub max_lines: Option<usize>,
    /// Shown in the meta line when a reply sits away from its parent.
    pub reply_to: Option<String>,
    /// Panel inner width (selected lines are padded to it).
    pub width: u16,
    /// Show "Comment on …"-style context for comments in a post list.
    pub mark_comment: bool,
    /// Which time the meta line shows (`commented` under activity sorts).
    pub use_commented: bool,
}

/// Width of the left margin before the content column at `level`.
pub fn content_x(level: usize) -> u16 {
    GUTTER + LEVEL * level.min(MAX_LEVEL) as u16 + AVATAR_W + AFTER_AVATAR
}

/// The part of a wide panel that items sit in: at most the grid plus the
/// measure (and a little air), centred, so a wide terminal doesn't leave the
/// text hugging the left edge.
pub fn column(area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    let max = content_x(0) + MEASURE + GUTTER;
    if area.width <= max {
        return area;
    }
    let x = area.x + (area.width - max) / 2;
    ratatui::layout::Rect {
        x,
        width: max,
        ..area
    }
}

/// Body width at `level` in a panel `width` wide.
pub fn body_width(level: usize, width: u16) -> u16 {
    width.saturating_sub(content_x(level)).clamp(10, MEASURE)
}

impl App {
    /// The cached picture of `url`, if it can be drawn now.
    pub(super) fn picture(&self, url: &str) -> bool {
        self.picker.is_some() && crate::media::path_for(&self.media_dir, url).exists()
    }

    /// An item's body rendered at `width` (cached by uuid, edit, width, reveal).
    pub(super) fn rendered(&mut self, r: &ItemRow, width: u16, reveal: bool) -> Rendered {
        let key = (r.uuid.clone(), r.edited.clone(), width, reveal);
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= super::RENDER_CACHE {
                self.cache.clear();
            }
            let t = &self.theme;
            let mut out = render(
                &r.body,
                &r.mimetype,
                &Options {
                    width,
                    reveal,
                    styles: &t.body,
                    colors: self.color != solidified_render::ColorMode::None,
                },
            );
            add_attachments(&mut out, &r.raw_json, &t.body, width);
            self.cache.insert(key.clone(), out);
        }
        self.cache[&key].clone()
    }

    /// Avatar column (4 × 2): a picture slot when cached, else initials.
    pub(super) fn avatar_cells(&mut self, r: &ItemRow) -> (Option<String>, [Span<'static>; 2]) {
        let url = match self.photos.get(&r.uuid) {
            Some(u) => u.clone(),
            None => {
                if self.photos.len() > 4096 {
                    self.photos.clear();
                }
                let u = photo_of(&r.raw_json);
                self.photos.insert(r.uuid.clone(), u.clone());
                u
            }
        };
        self.person_cells(&r.author_name, url.as_deref())
    }

    /// Avatar column for anyone: the picture slot when `url` is cached, else
    /// initials on the name's frame colour.
    pub(super) fn person_cells(
        &self,
        name: &str,
        url: Option<&str>,
    ) -> (Option<String>, [Span<'static>; 2]) {
        let blank = " ".repeat(AVATAR_W as usize);
        if let Some(u) = url.filter(|u| !u.is_empty() && self.picture(u)) {
            return (
                Some(u.to_owned()),
                [Span::raw(blank.clone()), Span::raw(blank)],
            );
        }
        let style = pill(&self.theme, name);
        let ini = initials(name);
        let w = AVATAR_W as usize;
        (
            None,
            [
                Span::styled(format!("{ini:^w$}"), style),
                Span::styled(blank, style),
            ],
        )
    }

    /// One post or comment on the grid: meta line, title, body (at the
    /// measure), action line. At least two lines tall (the avatar's height).
    pub(super) fn entry(&mut self, r: &ItemRow, o: &Opts) -> (Laid, Rendered) {
        let t = self.theme.clone();
        let level = o.level.min(MAX_LEVEL);
        let bw = body_width(level, o.width);
        let reveal = self.reveal && o.selected;
        let rendered = self.rendered(r, bw, reveal);
        let now = Utc::now().naive_utc();
        let has = |f: &str| r.flags.contains(&format!("\"{f}\""));
        let top = r.parent_mid.is_empty() || r.parent_mid == r.mid;

        // Header, as the web's card: padlock and name on the left; badges,
        // edited mark and time on the right; the address under the name.
        let mut left = Vec::new();
        if has("private") && !has("direct_message") {
            left.push(Span::styled(format!("{} ", t.body.icons.lock), t.muted));
        }
        left.push(Span::styled(
            r.author_name.clone(),
            t.base.add_modifier(Modifier::BOLD),
        ));
        let mut right: Vec<Span<'static>> = Vec::new();
        let mut badge = |s: &str, style: Style| {
            right.push(Span::styled(format!("{s}  "), style));
        };
        if has("direct_message") {
            badge(&format!("{} direct", t.body.icons.dm), t.accent);
        }
        if has("pinned") {
            badge(t.body.icons.pin, t.accent);
        }
        if has("starred") {
            badge(t.body.icons.star, t.accent);
        }
        if has("unseen") {
            badge(
                &format!("{} new", t.body.icons.new),
                t.accent.add_modifier(Modifier::BOLD),
            );
        }
        match r.local_state.as_str() {
            "pending" => badge("queued", t.warning.add_modifier(Modifier::ITALIC)),
            "failed" => badge("FAILED", t.danger),
            _ => {}
        }
        if !r.edited.is_empty() && r.edited != r.created {
            badge("✎", t.muted);
        }
        let ts = if o.use_commented {
            &r.commented
        } else {
            &r.created
        };
        right.push(Span::styled(when(ts, now), t.muted));
        let mut sub = Vec::new();
        if !r.author_addr.is_empty() {
            sub.push(Span::styled(r.author_addr.clone(), t.muted));
        }
        if let Some(who) = &o.reply_to {
            sub.push(Span::styled(format!("  ↳ {who}"), t.muted));
        }
        if o.mark_comment && !top {
            sub.push(Span::styled("  ↳ comment", t.muted));
        }

        // Content: header, title, body (cut), action bar.
        let mut content: Vec<Line<'static>> = vec![spread(left, right, bw)];
        if !sub.is_empty() {
            content.push(Line::from(sub));
        }
        if !r.title.is_empty() {
            content.push(Line::from(Span::styled(r.title.clone(), t.body.heading)));
        }
        let body_at = content.len();
        let max = o.max_lines.unwrap_or(usize::MAX);
        content.extend(rendered.lines.iter().take(max).cloned());
        if rendered.lines.len() > max {
            content.push(Line::from(Span::styled("… more", t.muted)));
        }
        // The web's action bar: on a thread's hero every reaction shows (bare
        // icon at zero) under a rule; on a feed card or a comment only
        // non-zero counts, so a quiet post has no bar at all.
        let hero = top && o.max_lines.is_none();
        let x = reactions(&r.raw_json);
        let mut bar: Vec<Span<'static>> = Vec::new();
        let mut act = |icon: &str, n: u32, me: bool, always: bool| {
            if !(always || n > 0 || me) {
                return;
            }
            if !bar.is_empty() {
                bar.push(Span::raw("   "));
            }
            let mut s = icon.to_owned();
            if n > 0 {
                s.push_str(&format!(" {n}"));
            }
            if me {
                s += " (you)";
            }
            bar.push(Span::styled(s, if me { t.accent } else { t.muted }));
        };
        act(t.body.icons.like, r.like_count, r.viewer_liked, hero);
        if self.dislike {
            act(
                t.body.icons.dislike,
                x.dislike_count,
                x.viewer_disliked,
                hero,
            );
        }
        // Private posts can't be repeated (the web hides the button).
        act(
            t.body.icons.repeat,
            x.announce_count,
            x.viewer_repeated,
            hero && !has("private"),
        );
        act(t.body.icons.reply, r.comment_count, false, false);
        if !bar.is_empty() {
            if hero {
                content.push(Line::from(Span::styled("─".repeat(bw as usize), t.rule)));
            }
            content.push(Line::from(bar));
        }
        if content.len() < 2 {
            content.push(Line::default());
        }

        // Margin: gutter, guides, avatar.
        let (pic, cells) = self.avatar_cells(r);
        let guides = o.guides.min(MAX_LEVEL);
        let mut laid = Laid {
            body: body_at,
            ..Default::default()
        };
        for (i, line) in content.into_iter().enumerate() {
            let mut spans = vec![Span::styled(if o.selected { "▌ " } else { "  " }, t.accent)];
            for _ in 0..guides {
                spans.push(Span::styled(" │ ", t.rule));
            }
            for _ in guides..level {
                spans.push(Span::raw("   "));
            }
            spans.push(match i {
                0 | 1 => cells[i].clone(),
                _ => Span::raw(" ".repeat(AVATAR_W as usize)),
            });
            spans.push(Span::raw("  "));
            spans.extend(line.spans);
            let line = Line::from(spans);
            laid.lines.push(if o.selected {
                raise(line, o.width, &t)
            } else {
                line
            });
        }
        if let Some(u) = pic {
            laid.avatars.push((0, GUTTER + LEVEL * level as u16, u));
        }
        (laid, rendered)
    }

    /// A blank line carrying `guides` thread guides (space between entries).
    pub(super) fn spacer(&self, guides: usize) -> Line<'static> {
        let t = &self.theme;
        let mut spans = vec![Span::raw("  ")];
        for _ in 0..guides.min(MAX_LEVEL) {
            spans.push(Span::styled(" │ ", t.rule));
        }
        Line::from(spans)
    }

    /// `──── label ────` across the content width.
    pub(super) fn rule(&self, label: &str, width: u16) -> Line<'static> {
        let t = &self.theme;
        let w = (width.saturating_sub(GUTTER) as usize).min(MEASURE as usize + 8);
        let text = format!(" {label} ");
        let side = w.saturating_sub(text.chars().count()) / 2;
        Line::from(vec![
            Span::raw("  "),
            Span::styled("─".repeat(side), t.rule),
            Span::styled(text, t.muted),
            Span::styled("─".repeat(side), t.rule),
        ])
    }
}

/// `left` and `right` on one line `width` wide, at least two cells apart.
fn spread(mut left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: u16) -> Line<'static> {
    let used: usize = left.iter().chain(&right).map(Span::width).sum();
    let pad = (width as usize).saturating_sub(used).max(2);
    left.push(Span::raw(" ".repeat(pad)));
    left.extend(right);
    Line::from(left)
}

/// The selected entry's lines get the `raised` background, padded to the
/// panel width (a line's style covers only its text otherwise).
pub fn raise(mut line: Line<'static>, width: u16, t: &Theme) -> Line<'static> {
    if t.raised == Style::new() {
        return line;
    }
    let used: usize = line.spans.iter().map(|s| s.width()).sum();
    let pad = (width as usize).saturating_sub(used);
    for s in line.spans.iter_mut().skip(1) {
        // The gutter bar keeps the page background; avatar pills keep theirs.
        if s.style.bg.is_none() {
            s.style = s.style.patch(t.raised);
        }
    }
    line.spans.push(Span::styled(" ".repeat(pad), t.raised));
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_follow_the_body_links() {
        let t = Theme::terminal(solidified_render::ColorMode::None);
        let mut out = Rendered {
            links: vec!["https://h/page".into()],
            ..Rendered::default()
        };
        let raw = r#"{"attach": [
            {"href": "https://h/attach/abc", "length": "2048", "type": "application/pdf", "title": "plan.pdf", "revision": "0"},
            {"href": "https://h/page", "length": 0, "type": "text/html", "title": ""},
            {"href": "/relative", "type": "x", "title": "skipped"}
        ]}"#;
        add_attachments(&mut out, raw, &t.body, 76);
        let text: Vec<String> = out.lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(text[0], "");
        assert!(text[1].contains("plan.pdf · 2.0 KB [2]"), "{text:?}");
        assert!(text[2].ends_with("page [1]"), "{text:?}");
        assert_eq!(out.links.len(), 2);
        let mut none = Rendered::default();
        add_attachments(&mut none, r#"{"attach": []}"#, &t.body, 76);
        assert!(none.lines.is_empty());
    }

    #[test]
    fn short_relative_times() {
        let now =
            NaiveDateTime::parse_from_str("2026-11-26 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        for (ts, want) in [
            ("2026-11-26 11:59:30", "now"),
            ("2026-11-26 11:55:00", "5m"),
            ("2026-11-26 09:00:00", "3h"),
            ("2026-11-24 12:00:00", "2d"),
            ("2026-11-02 12:00:00", "2 Nov"),
            ("2025-12-24 08:00:00", "24 Dec 2025"),
            ("garbage", "garbage"),
        ] {
            assert_eq!(when(ts, now), want, "{ts}");
        }
    }

    #[test]
    fn initials_and_photos() {
        assert_eq!(initials("Utsukta Spike"), "US");
        assert_eq!(initials("ann"), "AN");
        assert_eq!(initials("Mary Ann van Dyke"), "MD");
        assert_eq!(initials("  "), "?");
        assert_eq!(initials("Der Pepe (Hubzilla) ⁂"), "DP");
        let raw = r#"{"author":{"photo":{"src":"https://h/photo/profile/m/53"}}}"#;
        assert_eq!(
            photo_of(raw).as_deref(),
            Some("https://h/photo/profile/m/53")
        );
        assert_eq!(photo_of("{}"), None);
        assert_eq!(content_x(0), 8);
        assert_eq!(content_x(9), content_x(MAX_LEVEL));
        assert_eq!(body_width(0, 200), MEASURE);
    }
}
