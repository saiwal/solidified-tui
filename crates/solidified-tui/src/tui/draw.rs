//! Drawing. Colours come only from `app.theme`; with the `terminal` theme or
//! `NO_COLOR` everything is modifiers (bold, dim, reversed), so state is never
//! conveyed by colour alone.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use solidified_render::{Options, Theme, plain_text, render};
use solidified_store::{OutboxKind, OutboxRow, OutboxState};

use ratatui::layout::Size;
use ratatui_image::{Image, Resize};
use solidified_render::MediaKind;

use super::nav::{Module, Target};
use super::post;
use super::widgets::{self, AVATAR_W, BANNER_H, Kind, Pic, Placed, Row};
use super::windows::{Popup, WinKind, WinMode};
use super::{App, Daemon, Focus, Img, Mode, RENDER_CACHE, clamp};
use crate::ago;

fn count(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `s` on one line, at most `max` chars, ending in `…` when cut.
fn one_line(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.truncate(out.trim_end().len());
    if max > 0 {
        out.push('…');
    }
    out
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let [r] = Layout::horizontal([Constraint::Percentage(w)])
        .flex(Flex::Center)
        .areas(area);
    let [r] = Layout::vertical([Constraint::Percentage(h)])
        .flex(Flex::Center)
        .areas(r);
    r
}

/// A main-column panel; its border is highlighted while the column has focus.
pub(super) fn panel(app: &App, title: &str) -> Block<'static> {
    block(app, title, app.focus == Focus::Main)
}

pub(super) fn block(app: &App, title: &str, focused: bool) -> Block<'static> {
    let t = &app.theme;
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(if focused { t.border_focus } else { t.border })
        .title(Span::styled(format!(" {title} "), t.title))
}

/// A page's header row (the web's segmented switcher, design guidelines
/// "Page anatomy"): its halves left, the selected one reversed (so it shows
/// with `NO_COLOR` too), an optional muted note right. ←/→ switch.
/// Returns the area below it, after a blank line.
pub(super) fn switcher(
    f: &mut Frame,
    app: &App,
    area: Rect,
    segs: &[String],
    sel: usize,
    note: &str,
) -> Rect {
    let t = &app.theme;
    let [row, _, rest] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    let mut spans = vec![Span::raw("  ")];
    for (i, s) in segs.iter().enumerate() {
        spans.push(if i == sel {
            Span::styled(
                format!(" {s} "),
                t.accent.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            )
        } else {
            Span::styled(format!(" {s} "), t.muted)
        });
    }
    f.render_widget(Line::from(spans), row);
    if !note.is_empty() {
        f.render_widget(
            Line::from(Span::styled(format!("{note}  "), t.muted)).right_aligned(),
            row,
        );
    }
    rest
}

/// Pop-ups are always bordered, in the focus colour, on the base background.
pub(super) fn popup(app: &App, title: String) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(app.theme.border_focus)
        .style(app.theme.base)
        .title(Span::styled(format!(" {title} "), app.theme.title))
}

/// Where the columns go. Web breakpoints in terminal cells: the nav shows from
/// 110 columns (the web's `lg`), the widget column from 150 (`xl`). Below
/// that, a hidden column opens as a drawer while it has focus.
pub(super) struct Columns {
    pub nav: Option<Rect>,
    pub main: Rect,
    pub side: Option<Rect>,
}

const NAV_W: u16 = 24;
const SIDE_W: u16 = 38;
const NAV_FROM: u16 = 110;
const SIDE_FROM: u16 = 150;

pub(super) fn columns(area: Rect, nav_focused: bool, side_focused: bool) -> Columns {
    let (show_nav, show_side) = (area.width >= NAV_FROM, area.width >= SIDE_FROM);
    let [nav, rest] = Layout::horizontal([
        Constraint::Length(if show_nav { NAV_W } else { 0 }),
        Constraint::Fill(1),
    ])
    .areas(area);
    let [main, side] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(if show_side { SIDE_W } else { 0 }),
    ])
    .areas(rest);
    // One blank column between regions, so borders don't touch.
    let mut main = main;
    if show_nav {
        main.x += 1;
        main.width = main.width.saturating_sub(1);
    }
    if show_side {
        main.width = main.width.saturating_sub(1);
    }
    let drawer = |left: bool, w: u16| {
        let w = w.min(area.width);
        Rect {
            x: if left { area.x } else { area.right() - w },
            width: w,
            ..area
        }
    };
    Columns {
        nav: match (show_nav, nav_focused) {
            (true, _) => Some(nav),
            (false, true) => Some(drawer(true, NAV_W)),
            _ => None,
        },
        main,
        side: match (show_side, side_focused) {
            (true, _) => Some(side),
            (false, true) => Some(drawer(false, SIDE_W)),
            _ => None,
        },
    }
}

/// The nav column: groups of entries, the current view marked, counts as
/// badges; the channel at the bottom.
fn draw_nav(f: &mut Frame, app: &mut App, area: Rect, left_bottom: &[Placed]) {
    let t = &app.theme.clone();
    let focused = app.focus == Focus::Nav;
    let current = app.module();
    let b = block(app, "solidified-tui", focused);
    let inner = b.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(b.style(t.base), area);
    let lb_h: u16 = left_bottom
        .iter()
        .map(|w| widget_height(w, &widgets::rows(app, w), 10))
        .sum();
    let [list, lb, who] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Max(lb_h),
        Constraint::Length(1),
    ])
    .areas(inner);
    draw_widgets(f, app, lb, left_bottom, 10);
    let mut lines: Vec<Line> = Vec::new();
    let (mut i, mut sel_line) = (0, 0);
    for g in &app.nav {
        lines.push(Line::from(Span::styled(
            g.title.to_uppercase(),
            t.muted.add_modifier(Modifier::BOLD),
        )));
        for e in &g.entries {
            let here = e.target == Target::Module(current);
            let selected = focused && i == app.nav_sel;
            if selected {
                sel_line = lines.len();
            }
            let style = if selected {
                t.selected
            } else if here {
                t.accent.add_modifier(Modifier::BOLD)
            } else if matches!(e.target, Target::Web(_)) {
                t.muted
            } else {
                t.base
            };
            let badge = match e.target {
                Target::Module(Module::Notifications) if app.unread > 0 => {
                    format!(" ({})", app.unread)
                }
                Target::Module(Module::Outbox) if app.failed > 0 => {
                    format!(" ({} FAILED)", app.failed)
                }
                Target::Module(Module::Outbox) if app.queued > 0 => format!(" ({})", app.queued),
                Target::Web(_) => " ↗".into(),
                _ => String::new(),
            };
            lines.push(Line::from(vec![
                Span::styled(if here { "▌" } else { " " }, t.accent),
                Span::styled(format!("{}{badge}", e.label), style),
            ]));
            i += 1;
        }
        lines.push(Line::default());
    }
    let h = list.height as usize;
    let scroll = (sel_line + 1).saturating_sub(h) as u16;
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), list);
    // The channel in full, the hub after it muted and cut to fit.
    let w = list.width as usize;
    let me = match app.acct() {
        Some(a) => {
            let name = one_line(&a.channel, w);
            let hub = a.hub.split("://").nth(1).unwrap_or(&a.hub);
            let room = w.saturating_sub(name.chars().count());
            Line::from(vec![
                Span::styled(name, t.base.add_modifier(Modifier::BOLD)),
                Span::styled(one_line(&format!("@{hub}"), room), t.muted),
            ])
        }
        None => Line::from(Span::styled("no account", t.muted)),
    };
    f.render_widget(me, who);
}

/// The post composer widget: one quiet line on the card grid (no box), the
/// placeholder where a post's text would start and its key at the right.
fn draw_composer_line(f: &mut Frame, app: &App, area: Rect, focused: bool) {
    let t = &app.theme;
    // Inside where a panel's border would be, so it lines up with the cards.
    let col = post::column(Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(2),
        height: 1,
        ..area
    });
    let key = app
        .hint_pairs(&["post.new"])
        .into_iter()
        .next()
        .map(|(k, _)| k)
        .unwrap_or_default();
    let left = vec![
        Span::styled(if focused { "▌ " } else { "  " }, t.accent),
        Span::styled(" ✎  ", t.accent),
        Span::raw("  "),
        Span::styled("Write a post…", t.muted.add_modifier(Modifier::ITALIC)),
    ];
    let used: usize = left.iter().map(Span::width).sum::<usize>() + key.chars().count();
    let mut spans = left;
    spans.push(Span::raw(
        " ".repeat((col.width as usize).saturating_sub(used + 1)),
    ));
    spans.push(Span::styled(key, t.muted));
    let line = Line::from(spans);
    let line = if focused {
        post::raise(line, col.width, t)
    } else {
        line
    };
    f.render_widget(Paragraph::new(line).style(t.base), col);
}

/// A widget's box height: its rows (and detail lines) plus borders, at most
/// `cap`; a "web only" stub is one line.
fn widget_height(w: &Placed, rows: &[Row], cap: u16) -> u16 {
    match w.kind() {
        Kind::WebOnly => return 1,
        Kind::Composer => return 2, // its line and a blank one
        _ => {}
    }
    let lines: usize = rows.iter().map(row_height).sum();
    // A cover doesn't count against the cap: the card's text still shows.
    let cover = rows.iter().any(|r| matches!(r.pic, Some(Pic::Banner(_))));
    let cap = cap.saturating_add(if cover { BANNER_H } else { 0 });
    ((lines.max(1) + 2) as u16).min(cap)
}

/// Lines a widget row takes: its text, at least an avatar's 2, or a banner.
fn row_height(r: &Row) -> usize {
    let text = 1 + usize::from(!r.detail.is_empty());
    match r.pic {
        Some(Pic::Banner(_)) => BANNER_H as usize,
        Some(Pic::Avatar(_)) => text.max(2),
        None => text,
    }
}

/// Narrowest a widget gets beside others in a grid slot; a narrower
/// width steps up, as the web's container queries step 4 columns down to
/// 3, 2, 1 without changing what is saved.
const GRID_MIN: u16 = 24;

/// Packs a grid slot's widgets into rows of twelfths (the web's
/// `.slot-grid`): each widget with its span, at least what keeps it
/// `GRID_MIN` wide. Returns (index, span) per row.
fn grid(spans: &[u8], width: u16) -> Vec<Vec<(usize, u8)>> {
    let cols = (width / GRID_MIN).clamp(1, 12) as u8;
    let least = 12u8.div_ceil(cols);
    let mut out: Vec<Vec<(usize, u8)>> = Vec::new();
    let mut used = 12;
    for (i, &s) in spans.iter().enumerate() {
        let s = s.clamp(least, 12);
        if used + s > 12 {
            out.push(Vec::new());
            used = 0;
        }
        used += s;
        out.last_mut().expect("pushed").push((i, s));
    }
    out
}

/// Height of a grid slot: each row as tall as its tallest widget.
fn grid_height(app: &App, list: &[Placed], width: u16, cap: u16) -> u16 {
    let h: Vec<u16> = list
        .iter()
        .map(|w| widget_height(w, &widgets::rows(app, w), cap))
        .collect();
    let spans: Vec<u8> = list.iter().map(|w| w.span).collect();
    grid(&spans, width)
        .iter()
        .map(|r| r.iter().map(|&(i, _)| h[i]).max().unwrap_or(0))
        .sum()
}

/// Lays a grid slot (header, contentTop, footer) out in rows by width.
fn draw_grid(f: &mut Frame, app: &mut App, area: Rect, list: &[Placed], cap: u16) {
    if list.is_empty() || area.height == 0 {
        return;
    }
    let prepared: Vec<(&Placed, Vec<Row>)> =
        list.iter().map(|w| (w, widgets::rows(app, w))).collect();
    let spans: Vec<u8> = list.iter().map(|w| w.span).collect();
    let rows = grid(&spans, area.width);
    let heights = Layout::vertical(rows.iter().map(|r| {
        Constraint::Max(
            r.iter()
                .map(|&(i, _)| widget_height(prepared[i].0, &prepared[i].1, cap))
                .max()
                .unwrap_or(0),
        )
    }))
    .flex(Flex::Start)
    .split(area);
    for (r, band) in rows.iter().zip(heights.iter()) {
        let cells = Layout::horizontal(r.iter().map(|&(_, s)| Constraint::Ratio(s.into(), 12)))
            .flex(Flex::Start)
            .split(*band);
        for (&(i, _), cell) in r.iter().zip(cells.iter()) {
            let (w, rows) = &prepared[i];
            draw_widget(f, app, *cell, w, rows);
        }
    }
}

/// Stacks widgets top to bottom, each at its own height (at most `cap`).
fn draw_widgets(f: &mut Frame, app: &mut App, area: Rect, list: &[Placed], cap: u16) {
    if list.is_empty() || area.height == 0 {
        return;
    }
    let prepared: Vec<(&Placed, Vec<Row>)> =
        list.iter().map(|w| (w, widgets::rows(app, w))).collect();
    let areas = Layout::vertical(
        prepared
            .iter()
            .map(|(w, r)| Constraint::Max(widget_height(w, r, cap))),
    )
    .flex(Flex::Start)
    .split(area);
    for ((w, rows), r) in prepared.iter().zip(areas.iter()) {
        draw_widget(f, app, *r, w, rows);
    }
}

fn draw_widget(f: &mut Frame, app: &mut App, area: Rect, w: &Placed, rows: &[Row]) {
    let t = app.theme.clone();
    let kind = w.kind();
    f.render_widget(Clear, area);
    if kind == Kind::WebOnly {
        f.render_widget(
            Block::new()
                .borders(Borders::TOP)
                .border_style(t.border)
                .style(t.base)
                .title(Span::styled(
                    format!(" {} · web only ", w.def.label),
                    t.muted,
                )),
            area,
        );
        return;
    }
    let focused = app.focus == Focus::Widget(w.wkey());
    if kind == Kind::Composer {
        draw_composer_line(f, app, area, focused);
        return;
    }
    let title = match kind {
        Kind::Notifications => format!("{} · {} unread", w.def.label, app.unread),
        _ => widgets::title(app, w),
    };
    let b = block(app, &title, focused).style(t.base);
    if rows.is_empty() {
        let empty = match kind {
            Kind::Notifications => "No notifications yet.",
            Kind::SavedSearches => "None saved yet: / searches, then + saves it.",
            Kind::ChatRooms => "No rooms cached.",
            Kind::Connections => "No connections cached.",
            Kind::Drafts => "No drafts.",
            Kind::Messages => "No direct messages cached.",
            _ if widgets::doc_name(w).is_some_and(|d| {
                app.acct()
                    .and_then(|a| app.store.doc(a, &format!("w:{d}")).ok().flatten())
                    .is_none()
            }) =>
            {
                "Not fetched yet (the daemon fetches it while it's shown)."
            }
            Kind::Birthdays => "No birthdays in the next weeks.",
            Kind::Scheduled => "Nothing scheduled.",
            Kind::Activities => "No recent activity.",
            Kind::Tasks => "No open tasks.",
            Kind::Quotas => "No limits on this account.",
            Kind::Events => "No events in the next 30 days.",
            Kind::Links => "No links yet (e opens its settings).",
            Kind::Html | Kind::Embed => "Empty (e opens its settings).",
            Kind::RoomCard => "Pick a room (e opens its settings).",
            Kind::Clock => "No zones set (e opens its settings).",
            Kind::Rss => "No items (or the feed couldn't be read).",
            Kind::FilterPosts | Kind::SavedSearchPosts => "No posts.",
            _ => "Nothing here.",
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::raw("  "), Span::raw(empty)]))
                .wrap(Wrap { trim: false })
                .style(t.muted)
                .block(b),
            area,
        );
        return;
    }
    // Rows on the grid: gutter (`▌` while the widget has focus), avatar, text.
    let st = app.wstate.entry(w.wkey()).or_default();
    clamp(st, rows.len());
    let sel = st.selected().filter(|_| focused);
    let inner = b.inner(area);
    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let selected = sel == Some(i);
            let bar = || Span::styled(if selected { "▌ " } else { "  " }, t.accent);
            let indent = match r.pic {
                Some(Pic::Banner(_)) => {
                    return ListItem::new(vec![Line::default(); BANNER_H as usize]);
                }
                Some(Pic::Avatar(_)) => " ".repeat(AVATAR_W as usize + 2),
                None => String::new(),
            };
            let width = (inner.width.saturating_sub(post::GUTTER) as usize)
                .saturating_sub(indent.len())
                .min(post::MEASURE as usize);
            // Profile fields read label → value: the label quiet, the value
            // in the text tone (a plain row is the other way round).
            let field = kind == Kind::Profile && r.pic.is_none() && !r.strong;
            let (style, detail_style) = if field {
                (t.muted, t.base)
            } else if r.strong {
                (t.base.add_modifier(Modifier::BOLD), t.muted)
            } else {
                (t.base, t.muted)
            };
            // Unread notifications: weight plus a dot, not colour alone.
            let dot = kind == Kind::Notifications && r.strong;
            let mut head = vec![
                bar(),
                Span::raw(indent.clone()),
                Span::styled(
                    one_line(&r.label, width.saturating_sub(if dot { 2 } else { 0 })),
                    style,
                ),
            ];
            if dot {
                head.push(Span::styled(" ●", t.accent.add_modifier(Modifier::BOLD)));
            }
            let mut lines = vec![Line::from(head)];
            if !r.detail.is_empty() {
                lines.push(Line::from(vec![
                    bar(),
                    Span::styled(
                        format!("{indent}{}", one_line(&r.detail, width)),
                        detail_style,
                    ),
                ]));
            }
            if r.pic.is_some() && lines.len() < 2 {
                lines.push(Line::from(bar()));
            }
            if selected {
                lines = lines
                    .into_iter()
                    .map(|l| post::raise(l, inner.width, &t))
                    .collect();
            }
            ListItem::new(lines)
        })
        .collect();
    let st = app.wstate.entry(w.wkey()).or_default();
    f.render_stateful_widget(List::new(items).block(b), area, st);
    // Pictures over the rows the list left room for; only fully visible ones.
    let mut y = inner.y;
    for r in rows.iter().skip(st.offset()) {
        let h = row_height(r) as u16;
        if y + h > inner.bottom() {
            break;
        }
        let size = match &r.pic {
            Some(Pic::Avatar(_)) => Some(Size::new(AVATAR_W, 2)),
            Some(Pic::Banner(_)) => Some(Size::new(inner.width, BANNER_H)),
            None => None,
        };
        if let (Some(pic), Some(size)) = (&r.pic, size) {
            thumb(
                f,
                app,
                pic.url(),
                Rect::new(
                    if matches!(pic, Pic::Avatar(_)) {
                        inner.x + post::GUTTER
                    } else {
                        inner.x
                    },
                    y,
                    size.width,
                    size.height,
                ),
                matches!(pic, Pic::Banner(_)),
            );
        }
        y += h;
    }
}

/// Decoded widget pictures, by URL and cell size; bounded, and kept across
/// feed selection changes (unlike the shown post's images).
const THUMBS_MAX: usize = 64;

pub(super) fn draw_thumb(f: &mut Frame, app: &mut App, url: &str, area: Rect) {
    thumb(f, app, url, area, false);
}

/// `fill`: crop to the box's shape and fill it (the web's `object-cover`),
/// instead of fitting the whole picture inside it.
fn thumb(f: &mut Frame, app: &mut App, url: &str, area: Rect, fill: bool) {
    let key = (
        if fill {
            format!("cover:{url}")
        } else {
            url.to_owned()
        },
        area.width,
        area.height,
    );
    if !app.thumbs.contains_key(&key) {
        if app.thumbs.len() >= THUMBS_MAX {
            app.thumbs.clear();
        }
        let path = crate::media::path_for(&app.media_dir, url);
        let img = app
            .picker
            .as_ref()
            .and_then(|p| load_image(p, &path, area.as_size(), fill))
            .map_or(Img::Unavailable, Img::Ready);
        app.thumbs.insert(key.clone(), img);
    }
    if let Some(Img::Ready(p)) = app.thumbs.get(&key) {
        let s = p.size();
        // Centred in its box (a banner narrower than the column, say).
        let x = area.x + area.width.saturating_sub(s.width) / 2;
        let y = area.y + area.height.saturating_sub(s.height) / 2;
        f.render_widget(Image::new(p), Rect::new(x, y, s.width, s.height));
    }
}

/// The widget column: the page's `right` slot, then (terminal-only) the
/// outbox while anything is queued.
fn draw_side(f: &mut Frame, app: &mut App, area: Rect, right: &[Placed]) {
    let t = app.theme.clone();
    f.render_widget(Clear, area);
    f.render_widget(Block::new().style(t.base), area);
    let pending = app.queued + app.failed > 0;
    let [list, outbox] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(if pending { 3 } else { 0 }),
    ])
    .areas(area);
    draw_widgets(f, app, list, right, u16::MAX);
    if pending {
        let (text, style) = if app.failed > 0 {
            (
                format!("{} FAILED, {} queued: o to review", app.failed, app.queued),
                t.danger,
            )
        } else {
            (format!("{} queued, sent when online", app.queued), t.base)
        };
        f.render_widget(
            Paragraph::new(Span::styled(text, style))
                .block(block(&*app, "Outbox", false).style(t.base)),
            outbox,
        );
    }
}

/// What the feed shows: the stream, or a search over the cache.
pub(super) fn feed_label(app: &App) -> String {
    let base = feed_base_label(app);
    if app.search.is_some() || app.net.is_empty() || !matches!(app.stream, "network" | "direct") {
        return base;
    }
    if !app.net_local {
        return format!("{base} · filtered");
    }
    // Not answered by the hub (yet): say so, and what the cache couldn't check.
    let state = if app.net_loading() {
        "⟳ filtering on the hub… showing cached"
    } else {
        "cached"
    };
    let gaps = app.net.local_gaps();
    if gaps.is_empty() {
        format!("{base} · filtered ({state})")
    } else {
        format!(
            "{base} · filtered ({state}; not checked: {})",
            gaps.join(", ")
        )
    }
}

fn feed_base_label(app: &App) -> String {
    match (&app.search, app.stream) {
        (Some(q), _) => format!("Search \u{201c}{q}\u{201d}"),
        (None, "direct") if app.matrix_on => "Direct messages │ → Matrix".into(),
        (None, "direct") => "Direct messages".into(),
        (None, "channel") => "Channel".into(),
        (None, "pubstream") => "Public stream".into(),
        (None, _) => "Network".into(),
    }
}

pub(super) fn key_hint(app: &App) -> String {
    match &app.popup {
        Some(Popup::Links { .. }) => return " Enter or 1-9 open in browser  Esc back".into(),
        Some(Popup::Leader(..)) => return " press a key  Backspace up  Esc close".into(),
        Some(Popup::Help { .. }) => return " j/k scroll  any other key closes".into(),
        Some(Popup::Palette(_)) => {
            return " type to filter (apps, actions, posts)  ↑/↓ move  Enter go  Esc close".into();
        }
        Some(Popup::Recipients(_)) => {
            return " type to filter  ↑/↓ move  Enter add/remove, or write  Esc cancel".into();
        }
        Some(Popup::Audience(_)) => {
            return " type to find  ↑/↓ move  Enter choose · allow → deny → neither  Esc done"
                .into();
        }
        Some(Popup::Menu { .. }) => {
            return " Enter or the letter runs it  j/k move  Esc close".into();
        }
        Some(Popup::Layout {
            adding: Some(_), ..
        }) => return " Enter add  j/k move  Esc back".into(),
        Some(Popup::Settings(form)) => {
            return if form.edit.is_some() {
                " type  Enter done (one-line fields)  Ctrl+S done  Esc cancel".into()
            } else {
                " j/k field  Enter edit/change  s save (shared with the web)  Esc discard".into()
            };
        }
        Some(Popup::Layout { .. }) => {
            return " a add  e settings  w width  d remove  J/K move down/up  r reset slot to defaults  Esc done (saved as you go, shared with the web)".into();
        }
        None => {}
    }
    if let (Mode::Matrix(m), None) = (&app.mode, app.active_win())
        && let Some(h) = m.modal_hint()
    {
        return h.into();
    }
    let (acts, typing) = hint_actions(app);
    let mut k = app.hint(&acts);
    if !typing {
        let tail = app.hint(&["keys.sheet"]);
        k = format!("{k}  {tail}  {} more", app.keymap.leader_label());
    }
    if app.windows.iter().any(|w| w.mode == WinMode::Min) {
        k.push_str("  ");
        k.push_str(&app.hint(&["window.restore"]));
    }
    format!(" {}", k.trim_start())
}

/// The bottom row: the view's keys on the left (key in the base tone and
/// bold, what it does muted, as many as fit before `? keys  ␣ more`), the
/// status on the right. Popups and text fields keep their plain hint line.
fn bottom_line(app: &App, width: u16) -> Line<'static> {
    let t = &app.theme;
    let status = status_spans(app, t.muted);
    let status_w: usize = status.iter().map(Span::width).sum();
    let room = (width as usize).saturating_sub(status_w + 2);
    let mut left: Vec<Span<'static>> = match styled_hint(app, Some(room)) {
        Some(spans) => spans,
        None => vec![Span::styled(one_line(&key_hint(app), room), t.muted)],
    };
    let used: usize = left.iter().map(Span::width).sum();
    left.push(Span::raw(
        " ".repeat((width as usize).saturating_sub(used + status_w)),
    ));
    left.extend(status);
    Line::from(left)
}

/// The view's keys as styled spans fitting `room` columns, or `None` where
/// a popup, a modal or a text field owns the keys (`key_hint` says those).
fn styled_hint(app: &App, room: Option<usize>) -> Option<Vec<Span<'static>>> {
    let room = room?;
    if app.popup.is_some()
        || matches!(&app.mode, Mode::Matrix(m) if app.active_win().is_none() && m.modal_hint().is_some())
    {
        return None;
    }
    let (acts, typing) = hint_actions(app);
    if typing {
        return None;
    }
    let t = &app.theme;
    let pair = |k: String, l: String| {
        vec![
            Span::styled(k, t.base.add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {l}"), t.muted),
            Span::styled("  ", t.muted),
        ]
    };
    let mut tail = Vec::new();
    for (k, l) in app.hint_pairs(&["keys.sheet"]) {
        tail.extend(pair(k, l));
    }
    tail.extend(pair(app.keymap.leader_label(), "more".into()));
    if app.windows.iter().any(|w| w.mode == WinMode::Min) {
        for (k, l) in app.hint_pairs(&["window.restore"]) {
            tail.extend(pair(k, l));
        }
    }
    let width = |v: &[Span]| v.iter().map(Span::width).sum::<usize>();
    let mut out = vec![Span::raw(" ")];
    let budget = room.saturating_sub(width(&tail) + 1);
    for (k, l) in app.hint_pairs(&acts) {
        let p = pair(k, l);
        if width(&out) + width(&p) > budget {
            break;
        }
        out.extend(p);
    }
    out.extend(tail);
    out.pop(); // trailing separator
    Some(out)
}

/// The actions the hint line names here (the keys come from the keymap),
/// and whether a text field has the keys.
fn hint_actions(app: &App) -> (Vec<&'static str>, bool) {
    if let Some(i) = app.active_win() {
        return match &app.windows[i].kind {
            WinKind::Thread { .. } => {
                let mut v = vec!["post.reply", "post.like"];
                if app.dislike {
                    v.push("post.dislike");
                }
                v.extend([
                    "post.repeat",
                    "post.menu",
                    "reader.down",
                    "post.links",
                    "win.mode",
                    "win.minimise",
                    "back",
                ]);
                (v, false)
            }
            WinKind::Compose { target, .. } => {
                let mut v = vec!["composer.send", "back"];
                if super::windows::titled(target) {
                    v.push("composer.title");
                }
                let kind = super::postopts::Kind::of(target);
                if kind.has_audience() {
                    v.push("composer.audience");
                }
                if kind.has_options() {
                    v.push("composer.options");
                }
                v.extend(["composer.preview", "win.mode", "win.minimise"]);
                (v, true)
            }
        };
    }
    let v: Vec<&'static str> = match app.focus {
        Focus::Nav | Focus::Sections => vec!["list.next", "list.open", "back", "focus.next"],
        Focus::Widget(id) => {
            let kind = app.page().find(id).map_or(Kind::WebOnly, Placed::kind);
            let mut v = vec!["list.next", "list.open"];
            v.extend(match kind {
                Kind::Notifications => &["notifications.read_all"][..],
                Kind::Pomodoro => &["widget.reset"],
                Kind::Tasks => &["page.primary"],
                Kind::SavedSearches => &["item.delete"],
                _ => &[],
            });
            v.extend(["widget.settings", "back", "focus.next"]);
            v
        }
        Focus::Main | Focus::Window(_) => main_actions(app),
    };
    let typing = app.typing_any();
    (v, typing)
}

fn main_actions(app: &App) -> Vec<&'static str> {
    if app.search_input.is_some() {
        return vec!["line.submit", "back"];
    }
    match &app.mode {
        Mode::Feed => {
            let mut v = vec![];
            if app.search.is_some() {
                v.extend(["back", "feed.save_search"]);
            }
            v.extend(["list.open", "post.new", "post.reply", "post.like"]);
            if app.dislike {
                v.push("post.dislike");
            }
            v.extend([
                "post.repeat",
                "post.menu",
                "page.search",
                "reader.down",
                "post.links",
            ]);
            if app.stream == "direct" && app.matrix_on {
                v.push("page.tab_next");
            }
            v
        }
        Mode::Outbox { .. } => vec!["outbox.retry", "outbox.discard", "back"],
        Mode::Notifications { .. } => vec![
            "list.open",
            "notifications.web",
            "notifications.read_all",
            "back",
        ],
        Mode::Files { .. } => vec!["files.confirm", "list.next", "back"],
        Mode::Widgets(_) => vec!["focus.next"],
        Mode::Sheet(s) => super::pages::hints(s),
        Mode::Calendar(_) => vec![
            "list.next",
            "list.open",
            "page.primary",
            "item.edit",
            "item.delete",
            "calendar.next",
            "calendar.previous",
            "calendar.today",
            "calendar.task",
            "back",
        ],
        Mode::Notepad { .. } => vec![
            "list.next",
            "page.primary",
            "item.edit",
            "item.delete",
            "back",
        ],
        Mode::Wiki(v) if v.input.is_some() => vec!["line.submit", "back"],
        Mode::Directory(d) if d.input.is_some() => vec!["line.submit", "back"],
        Mode::Photos(p) if p.input.is_some() => vec!["line.submit", "back"],
        Mode::Bookmarks(b) if b.input.is_some() => vec!["line.submit", "back"],
        Mode::Bookmarks(_) => vec![
            "list.next",
            "list.open",
            "page.primary",
            "item.edit",
            "item.delete",
            "back",
        ],
        Mode::Manage(_) => vec![
            "list.next",
            "list.open",
            "manage.default",
            "page.primary",
            "back",
        ],
        Mode::Moderate(_) => vec![
            "list.next",
            "moderate.approve",
            "item.delete",
            "list.open",
            "back",
        ],
        Mode::Help(_) => vec!["list.next", "reader.down", "back"],
        Mode::Jellyfin(j) if j.typing() => vec!["line.submit", "back"],
        Mode::Matrix(m) => m.hint_actions(),
        Mode::Jellyfin(_) => vec![
            "list.open",
            "page.tab_next",
            "page.search",
            "jellyfin.mix",
            "player.toggle",
            "player.next",
            "player.forward",
            "player.volume_up",
            "player.stop",
            "player.fav",
            "jellyfin.lyrics",
            "jellyfin.share",
            "jellyfin.audience",
            "back",
        ],
        Mode::Photos(p) if p.album.is_none() => vec!["list.next", "list.open", "back"],
        Mode::Photos(_) => vec![
            "list.next",
            "photo.title",
            "photo.desc",
            "item.delete",
            "back",
        ],
        Mode::Directory(_) => vec!["list.next", "list.open", "page.search", "back"],
        Mode::Wiki(v) if v.wiki.is_none() => vec!["list.next", "list.open", "page.primary", "back"],
        Mode::Wiki(_) => vec![
            "list.next",
            "reader.down",
            "item.edit",
            "page.primary",
            "item.delete",
            "back",
        ],
        Mode::Collection { .. } => vec![
            "list.next",
            "reader.down",
            "collection.open",
            "page.primary",
            "item.edit",
            "item.delete",
            "back",
        ],
        Mode::Chat { .. } => vec![
            "list.open",
            "page.primary",
            "item.edit",
            "item.delete",
            "back",
        ],
        Mode::ChatRoom { .. } => vec!["chat.send", "chat.newline", "chat.older", "back"],
        Mode::Connections { input: Some(_), .. } => vec!["line.submit", "back"],
        Mode::Connections { .. } => {
            vec![
                "list.open",
                "connections.approve",
                "page.primary",
                "item.menu",
                "page.tab_next",
                "list.next",
                "back",
            ]
        }
    }
}

/// Daemon state and counts (the notice is a toast, `draw_toast`).
pub(super) fn status_spans(app: &App, base: Style) -> Vec<Span<'static>> {
    let t = &app.theme;
    let bold = base.add_modifier(Modifier::BOLD);
    let mut spans: Vec<Span> = Vec::new();
    // The banner already says "not running" / "offline".
    match &app.daemon {
        _ if banner(app).is_some() => {}
        Daemon::NotRunning => spans.push(Span::styled("daemon not running", bold.patch(t.warning))),
        Daemon::Running {
            online,
            last_sync,
            error,
        } => {
            spans.push(match online {
                Some(true) => Span::styled("online", base.patch(t.success)),
                Some(false) => Span::styled("OFFLINE", bold.patch(t.danger)),
                None => Span::styled("daemon starting", base),
            });
            if let Some(ts) = last_sync {
                spans.push(Span::styled(format!(" · synced {}", ago(*ts)), base));
            }
            if let Some(e) = error {
                spans.push(Span::styled(format!(" · {e}"), bold.patch(t.danger)));
            }
        }
    }
    let sep = |spans: &Vec<Span>| if spans.is_empty() { "" } else { " · " };
    if app.unread > 0 {
        spans.push(Span::styled(
            format!("{}{} unread", sep(&spans), app.unread),
            bold,
        ));
    }
    if app.queued > 0 {
        spans.push(Span::styled(
            format!("{}{} queued", sep(&spans), app.queued),
            base,
        ));
    }
    if app.failed > 0 {
        spans.push(Span::styled(
            format!("{}{} FAILED (o)", sep(&spans), app.failed),
            bold.patch(t.danger),
        ));
    }
    if !spans.is_empty() {
        spans.push(Span::raw(" "));
    }
    spans
}

/// The web's offline banner (`Layout.tsx`): one centred warning line at the
/// top while the hub can't be reached or no daemon runs, saying what still
/// works. `None` while online.
fn banner(app: &App) -> Option<&'static str> {
    match &app.daemon {
        Daemon::NotRunning => Some(
            "Daemon not running: showing cached content; what you write waits in the outbox. \
             Start it with `solidified-tui daemon`.",
        ),
        Daemon::Running {
            online: Some(false),
            ..
        } => Some(
            "Offline: showing cached content; what you write is queued and sent when the hub is back.",
        ),
        Daemon::Running { .. } => None,
    }
}

pub(super) fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    f.render_widget(Block::new().style(app.theme.base), area);
    let pills = app.windows.iter().any(|w| w.mode == WinMode::Min);
    let banner = banner(app);
    let [top, body, pill_row, keys] = Layout::vertical([
        Constraint::Length(u16::from(banner.is_some())),
        Constraint::Min(3),
        Constraint::Length(u16::from(pills)),
        Constraint::Length(1),
    ])
    .areas(area);
    if let Some(text) = banner {
        // Reversed: the warning colour as background, and still a solid bar
        // with NO_COLOR.
        let style = app
            .theme
            .base
            .patch(app.theme.warning)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED);
        f.render_widget(
            Paragraph::new(Line::from(format!(" {text} ")).centered()).style(style),
            top,
        );
    }
    f.render_widget(bottom_line(app, keys.width), keys);

    let page = app.page();
    let in_slot =
        |v: &[Placed]| matches!(app.focus, Focus::Widget(id) if v.iter().any(|w| w.wkey() == id));
    let cols = columns(
        body,
        app.focus == Focus::Nav || in_slot(&page.left_bottom),
        in_slot(&page.right),
    );

    // Main column: widgets above, the view, widgets below (HQ: widgets only).
    if matches!(app.mode, Mode::Widgets(_)) {
        let all: Vec<_> = page.top.iter().chain(&page.footer).cloned().collect();
        draw_grid(f, app, cols.main, &all, u16::MAX);
    } else {
        // The card feed is one centred column (its widgets with it), like
        // the web's content column; other pages use the full width.
        let area = if matches!(app.mode, Mode::Feed) && app.view == crate::config::FeedView::Cards {
            let c = post::column(cols.main);
            Rect {
                x: c.x.saturating_sub(1),
                width: (c.width + 2).min(cols.main.width),
                ..c
            }
        } else {
            cols.main
        };
        let [top, main, bottom] = Layout::vertical([
            Constraint::Max(grid_height(app, &page.top, area.width, 10)),
            Constraint::Fill(1),
            Constraint::Max(grid_height(app, &page.footer, area.width, 10)),
        ])
        .areas(area);
        draw_grid(f, app, top, &page.top, 10);
        draw_grid(f, app, bottom, &page.footer, 10);
        if matches!(app.mode, Mode::Feed) {
            draw_feed(f, app, main);
        }
        let main = super::sheet::draw_sections(f, app, main);
        draw_overlay(f, app, main);
    }
    if let Some(r) = cols.nav {
        draw_nav(f, app, r, &page.left_bottom);
    }
    if let Some(r) = cols.side {
        draw_side(f, app, r, &page.right);
    }
    draw_windows(f, app, cols.main, body);
    if pills {
        draw_pills(f, app, pill_row);
    }
    if app.popup.is_some() {
        dim(f, app, body);
        draw_popup(f, app, body);
    }
    draw_toast(f, app, body);
}

/// Most lines a toast shows; longer text is cut with "…".
const TOAST_LINES: usize = 4;

/// The current notice as a toast (the web's `ToastContainer`): bottom right
/// over everything, at most 48 columns, an accent bar on the left; it goes
/// away by itself (`App::sync_toast`).
fn draw_toast(f: &mut Frame, app: &App, body: Rect) {
    let Some(text) = &app.notice else {
        return;
    };
    let t = &app.theme;
    let w = body.width.saturating_sub(4).min(48);
    if w < 12 || body.height < 4 {
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    let inner = w as usize - 4; // border + bar + space
    let mut lines: Vec<String> = super::editor::wrap(&chars, inner)
        .into_iter()
        .map(|(a, b)| chars[a..b].iter().collect::<String>().trim_end().to_owned())
        .collect();
    if lines.len() > TOAST_LINES {
        lines.truncate(TOAST_LINES);
        lines[TOAST_LINES - 1].push('…');
    }
    let h = lines.len() as u16 + 2;
    let area = Rect {
        x: body.right().saturating_sub(w + 2),
        y: body.bottom().saturating_sub(h + 1),
        width: w,
        height: h.min(body.height),
    };
    f.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.border)
        .style(t.raised);
    let inner_area = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .map(|l| Line::from(vec![Span::styled("▌ ", t.accent), Span::raw(l)]))
                .collect::<Vec<_>>(),
        )
        .style(t.raised),
        inner_area,
    );
}

/// Fades everything drawn so far under a modal or popup (the web's backdrop,
/// `Theme::backdrop`). With `NO_COLOR` it is the dim modifier alone.
fn dim(f: &mut Frame, app: &App, area: Rect) {
    f.buffer_mut().set_style(area, app.theme.backdrop);
}

/// Opened posts and composers, bottom to top: page windows over the main
/// column, docks along the bottom right (newest rightmost), modals centred.
fn draw_windows(f: &mut Frame, app: &mut App, main: Rect, body: Rect) {
    let active = app.active_win();
    let dock_w = 72.min(body.width);
    let dock_h = (body.height * 3 / 5).max(10).min(body.height);
    let docks: Vec<u64> = app
        .windows
        .iter()
        .filter(|w| w.mode == WinMode::Dock)
        .map(|w| w.id)
        .collect();
    for i in 0..app.windows.len() {
        let (id, mode) = (app.windows[i].id, app.windows[i].mode);
        let area = match mode {
            WinMode::Min => continue,
            WinMode::Page => main,
            // At most 100 columns: text stays at the measure (TUI-DESIGN).
            WinMode::Modal => {
                let r = centered(body, 90, 88);
                let w = r.width.min(100);
                Rect {
                    x: body.x + (body.width - w) / 2,
                    width: w,
                    ..r
                }
            }
            WinMode::Dock => {
                let from_right = docks.len() - 1 - docks.iter().position(|d| *d == id).unwrap_or(0);
                let right = body
                    .right()
                    .saturating_sub(from_right as u16 * (dock_w + 1));
                Rect {
                    x: right.saturating_sub(dock_w).max(body.x),
                    y: body.bottom() - dock_h,
                    width: dock_w,
                    height: dock_h,
                }
            }
        };
        if mode == WinMode::Modal {
            dim(f, app, body);
        }
        f.render_widget(Clear, area);
        let focused = active == Some(i);
        if app.windows[i].typing() {
            draw_compose(f, app, area, i, focused);
        } else {
            draw_thread(f, app, area, i, focused);
        }
    }
}

/// Minimised windows as pills along the bottom, newest at the right.
fn draw_pills(f: &mut Frame, app: &App, row: Rect) {
    let t = &app.theme;
    let mut spans = Vec::new();
    for w in app.windows.iter().filter(|w| w.mode == WinMode::Min) {
        let icon = if w.typing() { "✎" } else { "▤" };
        spans.push(Span::styled(
            format!(" {icon} {} ", one_line(&w.name(), 24)),
            t.selected,
        ));
        spans.push(Span::raw(" "));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)).alignment(ratatui::layout::Alignment::Right),
        row,
    );
}

/// A window's frame: titled, highlighted while it has the keys. (Its mode is
/// said once, as a toast, when it changes.)
fn win_block(app: &App, title: String, focused: bool) -> Block<'static> {
    block(app, &title, focused).style(app.theme.base)
}

/// The search being typed, as a one-line box over the top of `area`.
fn draw_search_input(f: &mut Frame, app: &mut App, area: Rect) {
    let block = popup(app, "Search cached posts".into());
    let Some(ed) = &mut app.search_input else {
        return;
    };
    let r = Rect {
        height: 3.min(area.height),
        ..area
    };
    let inner = block.inner(r);
    let (rows, cur) = ed.view(inner.width.max(2) as usize, 1);
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(rows.into_iter().next().unwrap_or_default())
            .style(app.theme.base)
            .block(block),
        r,
    );
    f.set_cursor_position((inner.x + cur.1 as u16, inner.y));
}

/// A post and its comments (TUI-DESIGN "Threads"): the post as the hero, a
/// rule, then replies on the grid, nested by `post::LEVEL` with guides.
fn draw_thread(f: &mut Frame, app: &mut App, body: Rect, wi: usize, focused: bool) {
    let t = app.theme.clone();
    let WinKind::Thread { entries, sel, .. } = &app.windows[wi].kind else {
        return;
    };
    let (entries, sel) = (entries.clone(), *sel);
    let comments = entries.len() as u32 - 1;
    let block = win_block(
        app,
        match comments {
            0 => "Post".into(),
            n => format!("Post · {}", count(n, "comment", "comments")),
        },
        focused,
    );
    let inner = block.inner(body);
    let width = inner.width;

    // Comments sit one level up from their depth: first-level replies line up
    // with the post; a reply too deep to indent says whom it answers.
    let level = |d: usize| d.saturating_sub(1).min(post::MAX_LEVEL);
    let mut laid = post::Laid::default();
    let mut images: Vec<(usize, u16, (String, u16))> = Vec::new();
    let mut sel_line = 0;
    for (i, (it, depth)) in entries.iter().enumerate() {
        if i == sel {
            sel_line = laid.lines.len();
        }
        let lv = level(*depth);
        let reply_to = (*depth > post::MAX_LEVEL + 1)
            .then(|| {
                entries
                    .iter()
                    .find(|(p, _)| p.mid == it.thr_parent)
                    .map(|(p, _)| p.author_name.clone())
            })
            .flatten();
        let (e, rendered) = app.entry(
            it,
            &post::Opts {
                level: lv,
                guides: lv,
                selected: i == sel,
                max_lines: None,
                reply_to,
                width,
                mark_comment: false,
                use_commented: false,
            },
        );
        if i == sel {
            app.links = rendered.links.clone();
        }
        // Inline images, as in the preview: blank rows (carrying the entry's
        // margin) under each placeholder, the picture drawn over them below.
        let mut e = e;
        let (x, bw) = (post::content_x(lv), post::body_width(lv, width));
        let mut inserted = 0;
        for m in rendered.media.iter().filter(|m| m.kind == MediaKind::Image) {
            let Some((key, rows)) = image_rows(app, &m.url, bw) else {
                continue;
            };
            let at = e.body + m.line + inserted + 1;
            let Some(src) = e.lines.get(at - 1) else {
                continue;
            };
            let margin = Line::from(src.spans.iter().take(lv + 3).cloned().collect::<Vec<_>>());
            let margin = if i == sel {
                post::raise(margin, width, &t)
            } else {
                margin
            };
            e.lines.splice(at..at, std::iter::repeat_n(margin, rows));
            images.push((laid.lines.len() + at, x, key));
            inserted += rows;
        }
        laid.append(e);
        if i == 0 {
            laid.lines.push(Line::default());
            if comments > 0 {
                laid.lines
                    .push(app.rule(&count(comments, "comment", "comments"), width));
                laid.lines.push(Line::default());
            }
        } else {
            // The space before the next entry carries its guides, so a reply
            // hangs from its parent and a branch's end is where the guide stops.
            let next = entries.get(i + 1).map_or(0, |(_, d)| level(*d));
            laid.lines.push(app.spacer(next));
        }
    }

    // Keep the selection in view when it moves; manual J/K scrolling sticks.
    let height = inner.height as usize;
    let Some(scroll) = (match &mut app.windows[wi].kind {
        WinKind::Thread { scroll, fitted, .. } => {
            if *fitted != Some(sel) {
                let top = *scroll as usize;
                if sel_line < top || sel_line + 2 > top + height {
                    *scroll = sel_line.saturating_sub(height / 4) as u16;
                }
                *fitted = Some(sel);
            }
            let max = laid.lines.len().saturating_sub(height) as u16;
            *scroll = (*scroll).min(max);
            Some(*scroll)
        }
        _ => None,
    }) else {
        return;
    };
    f.render_widget(
        Paragraph::new(laid.lines)
            .style(t.base)
            .scroll((scroll, 0))
            .block(block),
        body,
    );
    draw_avatars(f, app, inner, scroll as usize, &laid.avatars);
    // Only images fully in view are drawn; a half-visible one stays blank.
    let (top, height) = (scroll as usize, inner.height as usize);
    for (at, x, key) in images {
        let Some(Img::Ready(p)) = app.images.get(&key) else {
            continue;
        };
        let size = p.size();
        if at >= top && at + size.height as usize <= top + height && x < inner.width {
            let area = Rect::new(
                inner.x + x,
                inner.y + (at - top) as u16,
                size.width.min(inner.width - x),
                size.height,
            );
            f.render_widget(Image::new(p), area);
        }
    }
}

/// One row of a list on the grid.
pub struct GridRow {
    /// A person (name, picture URL): avatar column with picture or initials.
    /// `None`: no avatar column (rooms, notes, outbox rows…).
    pub who: Option<(String, Option<String>)>,
    pub lines: Vec<Line<'static>>,
}

impl GridRow {
    pub fn new(lines: Vec<Line<'static>>) -> Self {
        GridRow { who: None, lines }
    }

    pub fn person(name: &str, photo: &str, lines: Vec<Line<'static>>) -> Self {
        GridRow {
            who: Some((name.to_owned(), Some(photo.to_owned()))),
            lines,
        }
    }
}

/// A list on the grid (TUI-DESIGN): `▌` on every line of the selected row
/// plus the `raised` background, an avatar column for people, and a blank
/// line between rows when `spaced`. The list scrolls through `st`.
pub fn grid_list(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    rows: Vec<GridRow>,
    st: &mut ratatui::widgets::ListState,
    spaced: bool,
) {
    let t = app.theme.clone();
    let sel = st.selected();
    let mut pics: Vec<Option<String>> = Vec::new();
    let mut heights: Vec<usize> = Vec::new();
    let items: Vec<ListItem> = rows
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let selected = sel == Some(i);
            let (pic, cells) = match &row.who {
                Some((name, url)) => {
                    let (p, c) = app.person_cells(name, url.as_deref());
                    (p, Some(c))
                }
                None => (None, None),
            };
            pics.push(pic);
            let mut content = row.lines;
            if cells.is_some() && content.len() < 2 {
                content.push(Line::default());
            }
            let mut lines: Vec<Line> = content
                .into_iter()
                .enumerate()
                .map(|(n, l)| {
                    let mut spans =
                        vec![Span::styled(if selected { "▌ " } else { "  " }, t.accent)];
                    if let Some(c) = &cells {
                        spans.push(match n {
                            0 | 1 => c[n].clone(),
                            _ => Span::raw(" ".repeat(AVATAR_W as usize)),
                        });
                        spans.push(Span::raw("  "));
                    }
                    spans.extend(l.spans);
                    let line = Line::from(spans);
                    if selected {
                        post::raise(line, area.width, &t)
                    } else {
                        line
                    }
                })
                .collect();
            if spaced {
                lines.push(Line::default());
            }
            heights.push(lines.len());
            ListItem::new(lines)
        })
        .collect();
    f.render_stateful_widget(List::new(items).style(t.base), area, st);
    // Pictures for the rows in view, fully visible ones only.
    let mut y = 0usize;
    let mut avatars = Vec::new();
    for (i, h) in heights.iter().enumerate().skip(st.offset()) {
        if y >= area.height as usize {
            break;
        }
        if let Some(u) = pics[i].take() {
            avatars.push((y, post::GUTTER, u));
        }
        y += h;
    }
    draw_avatars(f, app, area, 0, &avatars);
}

/// Pictures over laid-out lines scrolled by `scroll`; only fully visible ones.
fn draw_avatars(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    scroll: usize,
    avatars: &[(usize, u16, String)],
) {
    for (line, x, url) in avatars {
        if *line < scroll || line + 2 > scroll + area.height as usize || *x + AVATAR_W > area.width
        {
            continue;
        }
        let r = Rect::new(area.x + x, area.y + (line - scroll) as u16, AVATAR_W, 2);
        draw_thumb(f, app, url, r);
    }
}

fn draw_feed(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    if app.rows.is_empty() {
        let msg = if app.accounts.is_empty() {
            "No accounts. Run `solidified-tui login`."
        } else if app.search.is_some() {
            "No cached post or comment matches. / searches again, Esc ends the search."
        } else if app.net_loading() {
            "Filtering on the hub…"
        } else if app.stream == "channel" {
            "Nothing on your wall cached yet. Press s to sync, or c to write a post."
        } else if app.stream == "pubstream" {
            "Not fetched yet (the daemon fetches the public stream while it's shown)."
        } else if app.stream == "direct" {
            "No direct messages cached. Press s to sync, c to write one, H for the network stream."
        } else {
            "No cached posts. Press s to sync, or c to write one."
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(msg, t.muted),
            ]))
            .wrap(Wrap { trim: false })
            .style(t.base)
            .block(panel(
                app,
                &format!("{} · {}", feed_label(app), app.sort.label()),
            )),
            body,
        );
        draw_search_input(f, app, body);
        return;
    }
    if app.view == crate::config::FeedView::Cards {
        draw_cards(f, app, body);
        draw_search_input(f, app, body);
        return;
    }

    // Side by side when there is room, stacked otherwise.
    let (list_area, preview_area) = if body.width >= 100 {
        let [l, p] = Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
            .areas(body);
        (l, p)
    } else {
        let [l, p] =
            Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(body);
        (l, p)
    };

    // Two-line rows on the grid: avatar, `Name · when`, first line of text.
    let width = list_area.width.saturating_sub(3 + post::content_x(0)) as usize;
    let sel = app.list.selected();
    let now = chrono::Utc::now().naive_utc();
    let activity = app.sort != solidified_store::Sort::Newest;
    let rows = app.rows.clone();
    let mut pics: Vec<Option<String>> = Vec::new();
    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            // The gutter bar on both lines (a highlight symbol marks only one).
            let bar = || Span::styled(if sel == Some(i) { "▌ " } else { "  " }, t.accent);
            let summary = if r.title.is_empty() {
                plain_text(&r.body)
            } else {
                r.title.clone()
            };
            let ts = if activity { &r.commented } else { &r.created };
            let mut meta = vec![
                Span::styled(r.author_name.clone(), t.base.add_modifier(Modifier::BOLD)),
                Span::styled(" · ", t.rule),
                Span::styled(post::when(ts, now), t.muted),
            ];
            if r.comment_count > 0 {
                meta.push(Span::styled(
                    format!("  {} {}", t.body.icons.reply, r.comment_count),
                    t.muted,
                ));
            }
            if !r.parent_mid.is_empty() && r.parent_mid != r.mid {
                meta.push(Span::styled("  ↳ comment", t.muted));
            }
            if r.viewer_liked {
                meta.push(Span::styled("  ♥", t.accent));
            }
            if r.flags.contains("\"unseen\"") {
                meta.push(Span::styled("  ●", t.accent.add_modifier(Modifier::BOLD)));
            }
            match r.local_state.as_str() {
                "pending" => meta.push(Span::styled(
                    "  queued",
                    t.warning.add_modifier(Modifier::ITALIC),
                )),
                "failed" => meta.push(Span::styled("  FAILED", t.danger)),
                _ => {}
            }
            let (pic, [a, b]) = app.avatar_cells(r);
            pics.push(pic);
            let mut l0 = vec![bar(), a, Span::raw("  ")];
            l0.extend(meta);
            ListItem::new(Text::from(vec![
                Line::from(l0),
                Line::from(vec![
                    bar(),
                    b,
                    Span::raw("  "),
                    Span::styled(one_line(&summary, width), t.base),
                ]),
            ]))
        })
        .collect();
    let list_block = panel(
        app,
        &if app.search.is_some() {
            format!("{} · best match", feed_label(app))
        } else {
            format!("{} · {}", feed_label(app), app.sort.label())
        },
    );
    let list_inner = list_block.inner(list_area);
    f.render_stateful_widget(
        List::new(items).block(list_block).highlight_style(t.raised),
        list_area,
        &mut app.list,
    );
    // Each row is two lines; pictures for the rows in view.
    let first = app.list.offset();
    let avatars: Vec<(usize, u16, String)> = pics
        .into_iter()
        .enumerate()
        .skip(first)
        .filter_map(|(i, p)| Some(((i - first) * 2, post::GUTTER, p?)))
        .collect();
    draw_avatars(f, app, list_inner, 0, &avatars);
    draw_search_input(f, app, list_area);

    let Some(r) = app.selected().cloned() else {
        return;
    };
    // A different post: start at the top, spoilers hidden again.
    if app.shown.as_deref() != Some(r.uuid.as_str()) {
        app.shown = Some(r.uuid.clone());
        app.scroll = 0;
        app.reveal = false;
        app.images.clear(); // off-screen images are dropped, not kept decoded
    }
    let block = panel(app, "Post");
    // The grid's gutter on the left, so text never touches the border.
    let inner = block.inner(preview_area);
    let inner = Rect {
        x: inner.x + post::GUTTER,
        width: inner.width.saturating_sub(post::GUTTER),
        ..inner
    };
    let measure = inner.width.min(post::MEASURE);
    let key = (r.uuid.clone(), r.edited.clone(), measure, app.reveal);
    if !app.cache.contains_key(&key) {
        if app.cache.len() >= RENDER_CACHE {
            app.cache.clear();
        }
        let rendered = render(
            &r.body,
            &r.mimetype,
            &Options {
                width: measure.max(10),
                reveal: app.reveal,
                styles: &t.body,
                colors: app.color != solidified_render::ColorMode::None,
            },
        );
        app.cache.insert(key.clone(), rendered);
    }
    // Header on the grid: avatar beside name + address, then when and counts.
    let (pic, [a, b]) = app.avatar_cells(&r);
    let rendered = &app.cache[&key];
    app.links = rendered.links.clone();
    let now = chrono::Utc::now().naive_utc();
    let mut meta = vec![
        b,
        Span::raw("  "),
        Span::styled(post::when(&r.created, now), t.muted),
    ];
    let mut add = |s: String, style| {
        meta.push(Span::styled(" · ", t.rule));
        meta.push(Span::styled(s, style));
    };
    if r.comment_count > 0 {
        add(count(r.comment_count, "reply", "replies"), t.muted);
    }
    if r.like_count > 0 || r.viewer_liked {
        let you = if r.viewer_liked { " (you)" } else { "" };
        let style = if r.viewer_liked { t.accent } else { t.muted };
        add(
            format!("{}{you}", count(r.like_count, "like", "likes")),
            style,
        );
    }
    let x = post::reactions(&r.raw_json);
    if app.dislike && (x.dislike_count > 0 || x.viewer_disliked) {
        let you = if x.viewer_disliked { " (you)" } else { "" };
        let style = if x.viewer_disliked { t.accent } else { t.muted };
        add(
            format!("{}{you}", count(x.dislike_count, "dislike", "dislikes")),
            style,
        );
    }
    if x.announce_count > 0 || x.viewer_repeated {
        let you = if x.viewer_repeated { " (you)" } else { "" };
        let style = if x.viewer_repeated { t.accent } else { t.muted };
        add(
            format!("{}{you}", count(x.announce_count, "repeat", "repeats")),
            style,
        );
    }
    if !rendered.links.is_empty() {
        add(
            format!(
                "{} (L)",
                count(rendered.links.len() as u32, "link", "links")
            ),
            t.muted,
        );
    }
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            a,
            Span::raw("  "),
            Span::styled(r.author_name.clone(), t.base.add_modifier(Modifier::BOLD)),
            Span::styled(format!("  {}", r.author_addr), t.muted),
        ]),
        Line::from(meta),
        Line::default(),
    ];
    if !r.title.is_empty() {
        lines.push(Line::from(Span::styled(r.title.clone(), t.body.heading)));
    }
    let header = lines.len();
    let media = rendered.media.clone();
    lines.extend(rendered.lines.iter().cloned());

    // Inline images: reserve rows under each placeholder, draw after the text.
    let mut slots: Vec<(usize, (String, u16))> = Vec::new();
    let mut inserted = 0;
    for m in media.iter().filter(|m| m.kind == MediaKind::Image) {
        if let Some((key, rows)) = image_rows(app, &m.url, inner.width) {
            let at = header + m.line + inserted + 1;
            lines.splice(at..at, std::iter::repeat_n(Line::default(), rows));
            slots.push((at, key));
            inserted += rows;
        }
    }

    let max_scroll = lines.len().saturating_sub(inner.height as usize) as u16;
    app.scroll = app.scroll.min(max_scroll);
    let title = if max_scroll > 0 {
        format!("Post {}/{}", app.scroll + 1, max_scroll + 1)
    } else {
        "Post".into()
    };
    f.render_widget(panel(app, &title).style(t.base), preview_area);
    f.render_widget(
        Paragraph::new(lines).style(t.base).scroll((app.scroll, 0)),
        inner,
    );
    // Only images fully in view are drawn; a half-visible one stays blank.
    let (top, height) = (app.scroll as usize, inner.height as usize);
    for (at, key) in slots {
        let Some(Img::Ready(p)) = app.images.get(&key) else {
            continue;
        };
        let size = p.size();
        if at >= top && at + size.height as usize <= top + height {
            let area = Rect::new(
                inner.x,
                inner.y + (at - top) as u16,
                size.width.min(inner.width),
                size.height,
            );
            f.render_widget(Image::new(p), area);
        }
    }
    if let Some(u) = pic {
        draw_avatars(f, app, inner, top, &[(0, 0, u)]);
    }
}

/// Body lines a card shows before "… more".
const CARD_LINES: usize = 8;

/// The feed as cards, scrolled by whole cards so the selected one is in view.
fn draw_cards(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let block = panel(app, &format!("{} · {}", feed_label(app), app.sort.label()));
    let inner = block.inner(body);
    f.render_widget(block.style(t.base), body);
    let inner = post::column(inner);
    let sel = app.list.selected().unwrap_or(0).min(app.rows.len() - 1);
    if app.shown.as_deref() != Some(app.rows[sel].uuid.as_str()) {
        app.shown = Some(app.rows[sel].uuid.clone());
        app.reveal = false;
    }
    let rows = app.rows.clone();
    let activity = app.sort != solidified_store::Sort::Newest;
    let mut cards: Vec<post::Laid> = Vec::new();
    app.card_top = app.card_top.min(sel);
    // Move the top down until the selected card fits (or is the top).
    loop {
        cards.clear();
        let mut used = 0;
        for (i, r) in rows.iter().enumerate().skip(app.card_top) {
            let (mut c, rendered) = app.entry(
                r,
                &post::Opts {
                    level: 0,
                    guides: 0,
                    selected: i == sel,
                    max_lines: Some(CARD_LINES),
                    reply_to: None,
                    width: inner.width,
                    mark_comment: true,
                    use_commented: activity,
                },
            );
            if i == sel {
                app.links = rendered.links.clone();
            }
            c.lines.push(Line::default()); // space between cards, not boxes
            used += c.lines.len();
            cards.push(c);
            if i >= sel && used >= inner.height as usize {
                break;
            }
        }
        let to_sel: usize = cards
            .iter()
            .take(sel - app.card_top + 1)
            .map(|c| c.lines.len())
            .sum();
        if to_sel <= inner.height as usize || app.card_top == sel {
            break;
        }
        app.card_top += 1;
    }
    let mut laid = post::Laid::default();
    for c in cards {
        laid.append(c);
    }
    let avatars = std::mem::take(&mut laid.avatars);
    f.render_widget(Paragraph::new(laid.lines).style(t.base), inner);
    draw_avatars(f, app, inner, 0, &avatars);
}

/// Tallest inline image, in rows.
const IMAGE_ROWS: u16 = 14;

/// The cached picture of `url` fitted to `width` cells, loaded once: its
/// `app.images` key and height in rows. `None`: nothing to draw (no image
/// protocol, not downloaded yet, or undecodable).
fn image_rows(app: &mut App, url: &str, width: u16) -> Option<((String, u16), usize)> {
    let key = (url.to_owned(), width);
    if !app.images.contains_key(&key) {
        let path = crate::media::path_for(&app.media_dir, url);
        let img = app
            .picker
            .as_ref()
            .and_then(|p| load_image(p, &path, Size::new(width, IMAGE_ROWS), false))
            .map_or(Img::Unavailable, Img::Ready);
        app.images.insert(key.clone(), img);
    }
    match app.images.get(&key) {
        Some(Img::Ready(p)) => Some((key, p.size().height as usize)),
        _ => None,
    }
}

/// Decodes a cached image, bounded, and resizes it to the cell area at once:
/// the full-resolution bitmap lives only for the duration of this call.
fn load_image(
    picker: &ratatui_image::picker::Picker,
    path: &std::path::Path,
    size: Size,
    fill: bool,
) -> Option<ratatui_image::protocol::Protocol> {
    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(32 << 20);
    reader.limits(limits);
    let mut img = reader.decode().ok()?;
    if fill {
        // Centre crop to the box's pixel shape, so the fit fills it.
        let fs = picker.font_size();
        let (bw, bh) = (
            u32::from(size.width) * u32::from(fs.width),
            u32::from(size.height) * u32::from(fs.height),
        );
        let (w, h) = (img.width(), img.height());
        if bw > 0 && bh > 0 && w > 0 && h > 0 {
            let (cw, ch) = if u64::from(w) * u64::from(bh) > u64::from(h) * u64::from(bw) {
                ((u64::from(h) * u64::from(bw) / u64::from(bh)) as u32, h)
            } else {
                (w, (u64::from(w) * u64::from(bh) / u64::from(bw)) as u32)
            };
            img = img.crop_imm((w - cw) / 2, (h - ch) / 2, cw.max(1), ch.max(1));
        }
    }
    // Recently viewed: keep it through the cache's LRU pruning.
    if let Ok(f) = std::fs::File::options().write(true).open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    // A filled cover may be smaller than its box: scale it up to fill.
    let resize = if fill {
        Resize::Scale(Some(image::imageops::FilterType::Triangle))
    } else {
        Resize::Fit(None)
    };
    picker.new_protocol(img, size, resize).ok()
}

/// The composer: optional title row, the body editor (word-wrapped, real
/// terminal cursor), and with Ctrl+P a rendered preview beside it.
fn draw_compose(f: &mut Frame, app: &mut App, area: Rect, wi: usize, focused: bool) {
    let t = app.theme.clone();
    let colors = app.color != solidified_render::ColorMode::None;
    let WinKind::Compose {
        target,
        opts,
        fields_open,
        field,
        ..
    } = &app.windows[wi].kind
    else {
        return;
    };
    // The audience above the title; the options' fields under it, or (hidden
    // with Ctrl+O) what's set, beside the audience (`postopts`).
    let kind = super::postopts::Kind::of(target);
    let fields = if *fields_open {
        super::postopts::visible(app, kind)
    } else {
        Vec::new()
    };
    let line = super::postopts::line(app, kind, opts);
    // (label, value, focused, placeholder, typed in the field's editor)
    type Row = (&'static str, String, bool, &'static str, bool);
    let field_rows: Vec<Row> = fields
        .iter()
        .enumerate()
        .map(|(n, fl)| {
            let focused = *field == Some(n);
            let typed = focused
                && matches!(
                    fl.kind,
                    super::settings::FieldKind::Text
                        | super::settings::FieldKind::Number
                        | super::settings::FieldKind::Multi
                );
            let v = if typed {
                String::new() // the editor draws it
            } else if fl.kind == super::settings::FieldKind::Audience {
                line.as_ref().map(|l| l.0.clone()).unwrap_or_default()
            } else {
                super::postopts::field_text(kind, opts, fl)
            };
            (
                fl.label,
                v,
                focused,
                super::postopts::placeholder(fl.key),
                typed,
            )
        })
        .collect();
    // With the fields hidden, one line under the title says what's set.
    let opts_line = line.filter(|_| fields.is_empty());
    let heading = match target {
        Some((slot, _)) if super::notepad::of_slot(slot) == Some("") => "New note (BBCode)".into(),
        Some((slot, _)) if super::notepad::of_slot(slot).is_some() => "Edit note (BBCode)".into(),
        Some((slot, _)) if super::wiki::of_slot(slot).is_some() => {
            super::wiki::heading(app, slot).unwrap_or_default()
        }
        Some((slot, _)) if super::collection::of_slot(slot).is_some() => {
            let (c, uuid) = super::collection::of_slot(slot).expect("guarded");
            let verb = if uuid.is_empty() { "New" } else { "Edit" };
            format!("{verb} {} (BBCode)", c.one())
        }
        Some((slot, who)) if super::recipients::of_slot(slot).is_some() => {
            format!("Direct message to {who} (BBCode)")
        }
        Some((_, who)) => format!("Reply to {who}"),
        None => "New post (BBCode)".into(),
    };
    let block = win_block(app, heading, focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let WinKind::Compose {
        target,
        title,
        title_focus,
        ..
    } = &mut app.windows[wi].kind
    else {
        return;
    };

    let mut rest = inner;
    if super::windows::titled(target) {
        let [trow, sep, b] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(rest);
        let dm = target
            .as_ref()
            .is_some_and(|t| super::recipients::of_slot(&t.0).is_some());
        let label = if dm { "Subject: " } else { "Title: " };
        let w = trow.width.saturating_sub(label.len() as u16) as usize;
        let (rows, cur) = title.view(w.max(2), 1);
        let shown = rows.into_iter().next().unwrap_or_default();
        let tstyle = if title.is_blank() && !*title_focus {
            t.muted
        } else {
            t.base.add_modifier(Modifier::BOLD)
        };
        let shown = if title.is_blank() && !*title_focus {
            "(optional)".to_owned()
        } else {
            shown
        };
        f.render_widget(
            Line::from(vec![
                Span::styled(label, t.muted),
                Span::styled(shown, tstyle),
            ]),
            trow,
        );
        f.render_widget(
            Line::from(Span::styled("─".repeat(sep.width as usize), t.border)),
            sep,
        );
        if *title_focus {
            f.set_cursor_position((trow.x + label.len() as u16 + cur.1 as u16, trow.y));
        }
        rest = b;
    }
    if let Some((who, more)) = opts_line {
        let [orow, b] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(rest);
        let mut spans = vec![Span::styled(who.clone(), t.accent)];
        if !more.is_empty() {
            if !who.is_empty() {
                spans.push(Span::styled(" · ", t.rule));
            }
            spans.push(Span::styled(more, t.muted));
        }
        f.render_widget(Line::from(spans), orow);
        rest = b;
    }
    if !field_rows.is_empty() {
        let lw = field_rows
            .iter()
            .map(|r| r.0.chars().count())
            .max()
            .unwrap_or(0)
            + 2;
        let vw = (rest.width as usize).saturating_sub(lw + 2).max(2);
        // Each field's value rows (a summary wraps: up to 5 rows while typed,
        // 3 otherwise) and, for the focused one, the cursor in them.
        // A field's value rows and the cursor in them (row, column).
        type Block = (Vec<Span<'static>>, Option<(usize, usize)>);
        let mut blocks: Vec<Block> = Vec::new();
        let mut heights = Vec::new();
        for (_, v, _, ph, typed) in &field_rows {
            let (rows, cur): (Vec<Span<'static>>, _) = if *typed {
                let WinKind::Compose { field_ed, .. } = &mut app.windows[wi].kind else {
                    return;
                };
                let (text, cur) = field_ed.view(vw, 5);
                (
                    text.into_iter().map(|r| Span::styled(r, t.base)).collect(),
                    Some(cur),
                )
            } else if v.is_empty() {
                (vec![Span::styled(*ph, t.rule)], None)
            } else {
                let mut rows: Vec<String> = v
                    .lines()
                    .flat_map(|l| {
                        let cs: Vec<char> = l.chars().collect();
                        super::editor::wrap(&cs, vw)
                            .into_iter()
                            .map(|(a, b)| cs[a..b].iter().collect::<String>())
                            .collect::<Vec<_>>()
                    })
                    .collect();
                if rows.len() > 3 {
                    rows.truncate(3);
                    rows[2].push('…');
                }
                (
                    rows.into_iter().map(|r| Span::styled(r, t.base)).collect(),
                    None,
                )
            };
            heights.push(rows.len().max(1));
            blocks.push((rows, cur));
        }
        let n: usize = heights.iter().sum();
        let [frows, sep, b] = Layout::vertical([
            Constraint::Length((n as u16).min(rest.height.saturating_sub(2))),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(rest);
        let mut y = frows.y;
        for ((label, _, focused, _, _), (rows, cur)) in field_rows.iter().zip(blocks) {
            for (r, span) in rows.into_iter().enumerate() {
                if y >= frows.y + frows.height {
                    break;
                }
                let lead = if r == 0 {
                    format!("{label:<lw$}")
                } else {
                    " ".repeat(lw)
                };
                let line = Line::from(vec![
                    Span::styled(if *focused { "▌ " } else { "  " }, t.accent),
                    Span::styled(lead, t.muted),
                    span,
                ]);
                f.render_widget(
                    line,
                    Rect {
                        y,
                        height: 1,
                        ..frows
                    },
                );
                if cur.is_some_and(|c| c.0 == r) {
                    let c = cur.expect("checked");
                    f.set_cursor_position((frows.x + 2 + lw as u16 + c.1 as u16, y));
                }
                y += 1;
            }
        }
        f.render_widget(
            Line::from(Span::styled("─".repeat(sep.width as usize), t.border)),
            sep,
        );
        rest = b;
    }
    let WinKind::Compose {
        body,
        title_focus,
        preview,
        field,
        ..
    } = &mut app.windows[wi].kind
    else {
        return;
    };

    let (edit_area, preview_area) = if *preview {
        let [e, p] = if rest.width >= 80 {
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(rest)
        } else {
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(rest)
        };
        (e, Some(p))
    } else {
        (rest, None)
    };
    let (rows, cur) = body.view(edit_area.width as usize, edit_area.height as usize);
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|r| Line::from(Span::styled(r, t.base)))
        .collect();
    f.render_widget(Paragraph::new(lines).style(t.base), edit_area);
    if !*title_focus && field.is_none() {
        f.set_cursor_position((edit_area.x + cur.1 as u16, edit_area.y + cur.0 as u16));
    }

    if let Some(p) = preview_area {
        let pb = Block::new()
            .borders(ratatui::widgets::Borders::LEFT | ratatui::widgets::Borders::TOP)
            .border_style(t.border)
            .title(Span::styled(" preview ", t.muted));
        let pin = pb.inner(p);
        let r = render(
            &body.text(),
            "text/bbcode",
            &Options {
                width: pin.width.max(10),
                reveal: true,
                styles: &t.body,
                colors,
            },
        );
        f.render_widget(Paragraph::new(r.lines).style(t.base).block(pb), p);
    }
}

fn draw_chat_rooms(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let Mode::Chat { rooms, list } = &app.mode else {
        return;
    };
    let (rooms, mut st) = (rooms.clone(), *list);
    f.render_widget(Clear, body);
    let block = panel(app, &format!("Chat rooms · {}", rooms.len()));
    let inner = block.inner(body);
    f.render_widget(block.style(t.base), body);
    if rooms.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "No rooms cached. Create one on the web (Chatrooms app); with the daemon running they appear here.",
                t.muted,
            ))
            .wrap(Wrap { trim: true }),
            Rect {
                x: inner.x + post::GUTTER,
                width: inner.width.saturating_sub(post::GUTTER),
                ..inner
            },
        );
        return;
    }
    let grid: Vec<GridRow> = rooms
        .iter()
        .map(|r| {
            let mut detail = format!("{} present", r.in_room);
            if r.expire > 0 {
                detail.push_str(&format!(" · messages kept {} min", r.expire));
            }
            GridRow::new(vec![
                Line::from(Span::styled(
                    r.name.clone(),
                    t.base.add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(detail, t.muted)),
            ])
        })
        .collect();
    grid_list(f, app, inner, grid, &mut st, true);
    if let Mode::Chat { list, .. } = &mut app.mode {
        *list = st;
    }
}

/// Messages bottom-aligned, newest last; queued ones say so in words.
fn draw_chat_room(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let area = body;
    let Mode::ChatRoom {
        room,
        msgs,
        queued,
        presence,
        me,
        scroll,
        typing,
        ..
    } = &app.mode
    else {
        return;
    };
    let title = if presence.is_empty() {
        room.name.clone()
    } else {
        format!("{} · here: {presence}", room.name)
    };
    let block = panel(app, &title);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let now = chrono::Utc::now().naive_utc();
    let me = me.clone();
    let scroll = *scroll;
    let mut lines: Vec<ChatLine> = Vec::new();
    for m in msgs {
        let mine = !me.is_empty() && m.author_hash == me;
        let name = if mine { t.accent } else { t.base };
        lines.push(ChatLine {
            who: m.author_name.clone(),
            key: m.author_hash.clone(),
            head: vec![
                Span::styled(m.author_name.clone(), name.add_modifier(Modifier::BOLD)),
                Span::styled(" · ", t.rule),
                Span::styled(post::when(&m.created, now), t.muted),
            ],
            at: chrono::NaiveDateTime::parse_from_str(&m.created, "%Y-%m-%d %H:%M:%S").ok(),
            text: plain_text(&m.body),
            style: t.base,
            ..Default::default()
        });
    }
    lines.extend(queued.iter().map(|q| queued_line(&t, q, "o")));
    // Names from the room's messages; someone who hasn't written yet is "someone".
    let typers: Vec<String> = typing
        .iter()
        .map(|h| {
            msgs.iter()
                .rev()
                .find(|m| &m.author_hash == h)
                .map_or_else(|| "someone".to_owned(), |m| m.author_name.clone())
        })
        .collect();
    let (mut rows, _) = chat_lines(app, inner, &lines);
    if !typers.is_empty() {
        rows.push(Line::from(Span::styled(
            format!("  {} typing…", typers.join(", ")),
            t.muted.add_modifier(Modifier::ITALIC),
        )));
    }
    if let Mode::ChatRoom { input, .. } = &mut app.mode {
        draw_chat_pane(
            f,
            &t,
            inner,
            rows,
            scroll,
            "  No messages yet. Type below.",
            input,
        );
    }
}

/// One message for [`chat_lines`].
#[derive(Default)]
pub(super) struct ChatLine {
    /// The name the initials avatar is drawn from.
    pub who: String,
    /// Groups a run of one author's messages.
    pub key: String,
    pub head: Vec<Span<'static>>,
    pub at: Option<chrono::NaiveDateTime>,
    pub text: String,
    pub style: Style,
    /// Lines in the content column before / after the text (a quoted reply,
    /// reactions).
    pub pre: Vec<Line<'static>>,
    pub post: Vec<Line<'static>>,
    /// Marked with the selection bar.
    pub selected: bool,
}

/// A queued (or failed) message of ours: the state in words.
pub(super) fn queued_line(t: &Theme, q: &OutboxRow, fix: &str) -> ChatLine {
    let state = match q.state {
        OutboxState::Failed => {
            Span::styled(format!("  FAILED: {} ({fix})", q.last_error), t.danger)
        }
        _ => Span::styled("  sending…", t.muted.add_modifier(Modifier::ITALIC)),
    };
    ChatLine {
        who: "You".into(),
        key: String::new(),
        head: vec![
            Span::styled("You", t.accent.add_modifier(Modifier::BOLD)),
            state,
        ],
        at: None,
        text: q.body.clone(),
        style: t.muted,
        ..Default::default()
    }
}

/// Messages on the grid for a chat pane `inner` (log + rule + input):
/// initials avatar and the head once per run of one author's messages
/// (within 10 minutes), text at the measure. Also returns the rows of the
/// selected message (start, end), to scroll it into view.
pub(super) fn chat_lines(
    app: &App,
    inner: Rect,
    msgs: &[ChatLine],
) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let mut sel = None;
    let width = inner
        .width
        .saturating_sub(post::content_x(0))
        .clamp(2, post::MEASURE) as usize;
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut last: Option<(String, chrono::NaiveDateTime)> = None;
    for m in msgs {
        let same = match (&last, m.at) {
            (Some((k, t0)), Some(t1)) => *k == m.key && (t1 - *t0).num_minutes() < 10,
            _ => false,
        };
        let (_, cells) = app.person_cells(&m.who, None);
        let mut body: Vec<String> = Vec::new();
        for para in m.text.lines() {
            let chars: Vec<char> = para.chars().collect();
            for (s, e) in super::editor::wrap(&chars, width) {
                body.push(chars[s..e].iter().collect());
            }
        }
        let pad = || Span::raw(" ".repeat(AVATAR_W as usize));
        let mut content: Vec<Vec<Span<'static>>> = Vec::new();
        if !same {
            if !rows.is_empty() {
                rows.push(Line::default());
            }
            content.push(m.head.clone());
        }
        content.extend(m.pre.iter().map(|l| l.spans.clone()));
        content.extend(body.into_iter().map(|b| vec![Span::styled(b, m.style)]));
        content.extend(m.post.iter().map(|l| l.spans.clone()));
        let start = rows.len();
        for (n, c) in content.into_iter().enumerate() {
            let av = if same {
                pad()
            } else if n < 2 {
                cells[n].clone()
            } else {
                pad()
            };
            let bar = if m.selected {
                Span::styled("▌ ", app.theme.accent)
            } else {
                Span::raw("  ")
            };
            let mut spans = vec![bar, av, Span::raw("  ")];
            spans.extend(c);
            let line = Line::from(spans);
            rows.push(if m.selected {
                line.style(app.theme.raised)
            } else {
                line
            });
        }
        if m.selected {
            sel = Some((start, rows.len()));
        }
        last = m.at.map(|t1| (m.key.clone(), t1));
    }
    (rows, sel)
}

/// A chat pane in `inner`: the log bottom-aligned (scrolled up `scroll`
/// rows), a rule, and the input with the cursor.
pub(super) fn draw_chat_pane(
    f: &mut Frame,
    t: &Theme,
    inner: Rect,
    mut rows: Vec<Line<'static>>,
    scroll: usize,
    empty: &str,
    input: &mut super::editor::Editor,
) {
    let [log, sep, input_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(3),
    ])
    .areas(inner);
    if rows.is_empty() {
        rows.push(Line::from(Span::styled(empty.to_owned(), t.muted)));
    }
    let h = log.height as usize;
    let end = rows
        .len()
        .saturating_sub(scroll.min(rows.len().saturating_sub(h)));
    let start = end.saturating_sub(h);
    f.render_widget(Paragraph::new(rows[start..end].to_vec()).style(t.base), log);
    f.render_widget(
        Line::from(vec![
            Span::raw("  "),
            Span::styled("─".repeat(sep.width.saturating_sub(2) as usize), t.rule),
        ]),
        sep,
    );
    let (lines, cur) = input.view(
        input_area.width.saturating_sub(4).max(2) as usize,
        input_area.height as usize,
    );
    let text: Vec<Line> = lines
        .into_iter()
        .enumerate()
        .map(|(n, l)| {
            Line::from(vec![
                Span::styled(if n == 0 { "› " } else { "  " }, t.accent),
                Span::raw(l),
            ])
        })
        .collect();
    let at = Rect {
        x: input_area.x + post::GUTTER,
        width: input_area.width.saturating_sub(post::GUTTER),
        ..input_area
    };
    f.render_widget(Paragraph::new(text).style(t.base), at);
    f.set_cursor_position((at.x + 2 + cur.1 as u16, at.y + cur.0 as u16));
}

/// The connection list, pending requests first. State is text: "PENDING",
/// "forum", "unreachable", never colour alone.
fn draw_connections(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let area = body;
    let Mode::Connections {
        rows,
        filter,
        input,
        ..
    } = &app.mode
    else {
        return;
    };
    let width = area.width.saturating_sub(4 + post::content_x(0)) as usize;
    let now = chrono::Utc::now().naive_utc();
    let grid: Vec<GridRow> = rows
        .iter()
        .map(|c| {
            let mut head = vec![Span::styled(
                c.name.clone(),
                t.base.add_modifier(Modifier::BOLD),
            )];
            if c.pending {
                head.push(Span::styled(
                    "  wants to connect · a approves",
                    t.warning.add_modifier(Modifier::BOLD),
                ));
            }
            if c.is_forum {
                head.push(Span::styled(" · ", t.rule));
                head.push(Span::styled("forum", t.muted));
            }
            if c.unreachable {
                head.push(Span::styled("  unreachable", t.danger));
            }
            for b in super::connections::badges(c) {
                head.push(Span::styled(" · ", t.rule));
                head.push(Span::styled(b, t.warning));
            }
            if !c.role.is_empty() && c.role != "default" {
                head.push(Span::styled(" · ", t.rule));
                head.push(Span::styled(c.role.clone(), t.muted));
            }
            let detail = format!(
                "{} · {} · since {}",
                c.address,
                c.network,
                post::when(&c.connected, now)
            );
            GridRow::person(
                &c.name,
                &c.photo,
                vec![
                    Line::from(head),
                    Line::from(Span::styled(one_line(&detail, width), t.muted)),
                ],
            )
        })
        .collect();
    // Counts on the switcher, like the web's tab bubbles (none at 0).
    let all = app
        .acct()
        .and_then(|a| app.store.connections(a).ok())
        .unwrap_or_default();
    let segs: Vec<String> = super::ConnFilter::ALL
        .iter()
        .map(|f| match all.iter().filter(|c| f.keep(c)).count() {
            0 => f.label().to_owned(),
            n => format!("{} {n}", f.label()),
        })
        .collect();
    let sel = super::ConnFilter::ALL
        .iter()
        .position(|x| x == filter)
        .unwrap_or(0);
    let has_input = input.is_some();
    let block = panel(app, "Connections");
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let inner = switcher(f, app, inner, &segs, sel, "");
    let [list_area, input_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(if has_input { 2 } else { 0 }),
    ])
    .areas(inner);
    if grid.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "  Nobody here. n connects to someone.",
                t.muted,
            )),
            list_area,
        );
    } else if let Mode::Connections { list, .. } = &app.mode {
        let mut st = *list;
        grid_list(f, app, list_area, grid, &mut st, true);
        if let Mode::Connections { list, .. } = &mut app.mode {
            *list = st;
        }
    }
    if let Mode::Connections {
        input: Some(ed), ..
    } = &mut app.mode
    {
        let label = "Connect to (nick@hub or URL): ";
        let w = input_area.width.saturating_sub(label.len() as u16) as usize;
        let (rows, cur) = ed.view(w.max(2), 1);
        let [sep, line] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(input_area);
        f.render_widget(
            Line::from(vec![
                Span::raw("  "),
                Span::styled("─".repeat(sep.width.saturating_sub(2) as usize), t.rule),
            ]),
            sep,
        );
        f.render_widget(
            Line::from(vec![
                Span::raw("  "),
                Span::styled(label, t.muted),
                Span::styled(rows.into_iter().next().unwrap_or_default(), t.base),
            ]),
            line,
        );
        f.set_cursor_position((line.x + 2 + label.len() as u16 + cur.1 as u16, line.y));
    }
}

/// What an outbox row will do, in words.
fn outbox_what(r: &solidified_store::OutboxRow) -> String {
    match r.kind {
        OutboxKind::Post => format!("post: {}", plain_text(&r.body)),
        OutboxKind::Comment => format!("reply: {}", plain_text(&r.body)),
        OutboxKind::React if r.desired == Some(false) => "unlike".into(),
        OutboxKind::React => "like".into(),
        OutboxKind::Dislike if r.desired == Some(false) => "undo dislike".into(),
        OutboxKind::Dislike => "dislike".into(),
        OutboxKind::Repeat if r.desired == Some(false) => "undo repeat".into(),
        OutboxKind::Repeat => "repeat".into(),
        OutboxKind::Star if r.desired == Some(false) => "unstar".into(),
        OutboxKind::Star => "star".into(),
        OutboxKind::NotifySeen => "mark notification read".into(),
        OutboxKind::NotifyAllSeen => "mark all notifications read".into(),
        OutboxKind::Connect => format!("connect to {}", r.target),
        OutboxKind::Approve => "approve connection request".into(),
        OutboxKind::Chat => format!("chat: {}", plain_text(&r.body)),
        OutboxKind::WidgetSlot => format!("widget layout: {}", r.target),
        OutboxKind::DraftSave => "save a draft on the hub".into(),
        OutboxKind::DraftDelete => "delete a draft on the hub".into(),
        OutboxKind::EventCreate | OutboxKind::EventEdit => {
            let ev: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
            format!("event: {}", ev["title"].as_str().unwrap_or(""))
        }
        OutboxKind::EventDelete => format!("delete event {}", r.target),
        OutboxKind::TaskDone => if r.desired == Some(false) {
            "reopen a task"
        } else {
            "complete a task"
        }
        .into(),
        OutboxKind::TaskCreate => {
            let t: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
            format!("task: {}", t["summary"].as_str().unwrap_or(""))
        }
        OutboxKind::NoteCreate | OutboxKind::NoteEdit => format!("note: {}", plain_text(&r.body)),
        OutboxKind::NoteDelete => "delete a note".into(),
        OutboxKind::CollCreate | OutboxKind::CollEdit => {
            let p: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
            let what = match r.target.as_str() {
                "articles" => "new article",
                "cards" => "new card",
                "webpages" => "new webpage",
                _ => "edit",
            };
            format!("{what}: {}", p["title"].as_str().unwrap_or(""))
        }
        OutboxKind::CollDelete => match r.body.as_str() {
            "webpages" => "delete a webpage".into(),
            "cards" => "delete a card".into(),
            _ => "delete an article".into(),
        },
        OutboxKind::WikiSave | OutboxKind::WikiDelete => {
            let (wiki, page) = r.target.split_once('/').unwrap_or(("", &r.target));
            let what = if r.kind == OutboxKind::WikiSave {
                "save"
            } else {
                "delete"
            };
            format!(
                "{what} wiki page {} in {}",
                solidified_api::wiki_name_decode(page),
                solidified_api::wiki_name_decode(wiki)
            )
        }
        OutboxKind::WikiCreate => format!("new wiki: {}", r.body),
        OutboxKind::PhotoEdit => {
            let field = r.target.rsplit('/').next().unwrap_or("");
            format!("photo {field}: {}", r.body)
        }
        OutboxKind::PhotoDelete => "delete a photo".into(),
        OutboxKind::BookmarkAdd => {
            let b: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
            format!("bookmark {}", b["url"].as_str().unwrap_or(""))
        }
        OutboxKind::BookmarkEdit if r.target.starts_with("folder/") => {
            "rename a bookmark folder".into()
        }
        OutboxKind::BookmarkEdit => "change a bookmark".into(),
        OutboxKind::BookmarkDelete if r.target.starts_with("folder/") => {
            "delete a bookmark folder".into()
        }
        OutboxKind::BookmarkDelete => "delete a bookmark".into(),
        OutboxKind::SavedSearchAdd => format!("save the search \u{201c}{}\u{201d}", r.target),
        OutboxKind::SavedSearchDelete => "remove a saved search".into(),
        OutboxKind::NpAudience => format!("show now playing to: {}", r.body),
        OutboxKind::Setting => format!("setting {}: {}", r.target, r.body),
        OutboxKind::ManageDefault => format!("make channel {} the default", r.body),
        OutboxKind::Moderate => format!("{} a moderated item", r.body),
        OutboxKind::HubWrite | OutboxKind::HubCreate => {
            r.title.split('\n').next().unwrap_or(&r.target).to_owned()
        }
        OutboxKind::MxSend => format!("Matrix message: {}", r.body),
    }
}

/// The outbox: state word, then what it does; the error under it.
fn draw_outbox(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Outbox { rows, list } = &app.mode else {
        return;
    };
    let (rows, mut st) = (rows.clone(), *list);
    f.render_widget(Clear, area);
    let block = panel(app, &format!("Outbox · {}", rows.len()));
    let inner = block.inner(area);
    f.render_widget(block.style(t.base), area);
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled("  Nothing queued.", t.muted)),
            inner,
        );
        return;
    }
    let width = inner
        .width
        .saturating_sub(post::GUTTER + 2)
        .min(post::MEASURE) as usize;
    let grid: Vec<GridRow> = rows
        .iter()
        .map(|r| {
            let state = match r.state {
                OutboxState::Failed => Span::styled("FAILED", t.danger),
                OutboxState::Unknown => Span::styled("checking", t.warning),
                OutboxState::RetryWait => Span::styled("retrying", t.warning),
                OutboxState::Sending => Span::styled("sending", t.accent),
                _ => Span::styled("queued", t.muted),
            };
            let mut lines = vec![Line::from(vec![
                state,
                Span::styled(" · ", t.rule),
                Span::styled(one_line(&outbox_what(r), width.saturating_sub(12)), t.base),
            ])];
            if !r.last_error.is_empty() {
                lines.push(Line::from(Span::styled(
                    one_line(&r.last_error, width),
                    t.muted,
                )));
            }
            GridRow::new(lines)
        })
        .collect();
    grid_list(f, app, inner, grid, &mut st, true);
    if let Mode::Outbox { list, .. } = &mut app.mode {
        *list = st;
    }
}

/// Notifications: avatar, `Name · when` (bold and `● new` while unread),
/// then what happened.
fn draw_notifications(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Notifications { rows, list } = &app.mode else {
        return;
    };
    let (rows, mut st) = (rows.clone(), *list);
    f.render_widget(Clear, area);
    let block = panel(app, &format!("Notifications · {} unread", app.unread));
    let inner = block.inner(area);
    f.render_widget(block.style(t.base), area);
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled("  No notifications yet.", t.muted)),
            inner,
        );
        return;
    }
    let width = inner
        .width
        .saturating_sub(post::content_x(0))
        .min(post::MEASURE) as usize;
    let now = chrono::Utc::now().naive_utc();
    let grid: Vec<GridRow> = rows
        .iter()
        .map(|n| {
            // Unread is marked by a dot and weight, not colour alone.
            let name = if n.seen {
                t.base
            } else {
                t.base.add_modifier(Modifier::BOLD)
            };
            let mut head = vec![
                Span::styled(n.name.clone(), name),
                Span::styled(" · ", t.rule),
                Span::styled(post::when(&n.when, now), t.muted),
            ];
            if !n.seen {
                head.push(Span::styled(
                    "  ● new",
                    t.accent.add_modifier(Modifier::BOLD),
                ));
            }
            let msg = if n.seen { t.muted } else { t.base };
            GridRow::person(
                &n.name,
                &n.photo,
                vec![
                    Line::from(head),
                    Line::from(Span::styled(one_line(&n.message, width), msg)),
                ],
            )
        })
        .collect();
    grid_list(f, app, inner, grid, &mut st, true);
    if let Mode::Notifications { list, .. } = &mut app.mode {
        *list = st;
    }
}

fn draw_overlay(f: &mut Frame, app: &mut App, main: Rect) {
    let t = app.theme.clone();
    match &app.mode {
        Mode::Feed | Mode::Widgets(_) => {}
        Mode::Calendar(_) => super::calendar::draw(f, app, main),
        Mode::Notepad { .. } => super::notepad::draw(f, app, main),
        Mode::Collection { .. } => super::collection::draw(f, app, main),
        Mode::Wiki(_) => super::wiki::draw(f, app, main),
        Mode::Directory(_) => super::directory::draw(f, app, main),
        Mode::Photos(_) => super::photos::draw(f, app, main),
        Mode::Bookmarks(_) => super::bookmarks::draw(f, app, main),
        Mode::Manage(_) => super::manage::draw(f, app, main),
        Mode::Moderate(_) => super::moderate::draw(f, app, main),
        Mode::Help(_) => super::help::draw(f, app, main),
        Mode::Jellyfin(_) => super::jellyfin::draw(f, app, main),
        Mode::Sheet(_) => super::sheet::draw(f, app, main),
        Mode::Matrix(_) => super::matrix::draw(f, app, main),
        Mode::Connections { .. } => draw_connections(f, app, main),
        Mode::Chat { .. } => draw_chat_rooms(f, app, main),
        Mode::ChatRoom { .. } => draw_chat_room(f, app, main),
        Mode::Outbox { .. } => draw_outbox(f, app, main),
        Mode::Notifications { .. } => draw_notifications(f, app, main),
        Mode::Files { scroll } => {
            let area = main;
            let mut lines: Vec<Line> = Vec::new();
            if app.roots.is_empty() {
                lines.push(Line::from(Span::styled(
                    "No synced folders. Add to config.toml:",
                    t.base,
                )));
                for l in ["[[files]]", "local = \"~/Hubzilla\"", "remote = \"\""] {
                    lines.push(Line::from(Span::styled(format!("  {l}"), t.body.code)));
                }
            }
            for c in &app.roots {
                lines.push(Line::from(Span::styled(
                    crate::files::label(c),
                    t.base.add_modifier(Modifier::BOLD),
                )));
                match app.store.root_status(&c.root.id).ok().flatten() {
                    Some(s) => {
                        let st = if s.error.is_empty() {
                            t.muted
                        } else {
                            t.danger
                        };
                        lines.push(Line::from(Span::styled(
                            format!("  synced {}: {}", ago(s.at), s.summary),
                            st,
                        )));
                        if s.held_deletes > 0 {
                            lines.push(Line::from(Span::styled(
                                format!(
                                    "  {} deletes held for safety · D runs them",
                                    s.held_deletes
                                ),
                                t.warning.add_modifier(Modifier::BOLD),
                            )));
                        }
                    }
                    None => lines.push(Line::from(Span::styled("  not synced yet", t.muted))),
                }
                for (state, path, error) in crate::files::problems(&app.store, c) {
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {state}"), t.danger),
                        Span::styled(" · ", t.rule),
                        Span::styled(path, t.base),
                        Span::styled(format!("  {error}"), t.muted),
                    ]));
                }
                lines.push(Line::default());
            }
            f.render_widget(Clear, area);
            let block = panel(app, "Synced folders");
            let inner = block.inner(area);
            f.render_widget(block.style(t.base), area);
            f.render_widget(
                Paragraph::new(lines)
                    .style(t.base)
                    .wrap(Wrap { trim: false })
                    .scroll((*scroll, 0)),
                Rect {
                    x: inner.x + post::GUTTER,
                    width: inner
                        .width
                        .saturating_sub(post::GUTTER)
                        .min(post::MEASURE + 8),
                    ..inner
                },
            );
        }
    }
}

/// The open pop-up: the shown post's links, or a ⋯ menu.
fn draw_popup(f: &mut Frame, app: &mut App, body: Rect) {
    if matches!(app.popup, Some(Popup::Settings(_))) {
        return super::settings::draw(f, app, body);
    }
    if matches!(app.popup, Some(Popup::Palette(_))) {
        return super::palette::draw(f, app, body);
    }
    if matches!(app.popup, Some(Popup::Recipients(_))) {
        return super::recipients::draw(f, app, body);
    }
    if matches!(app.popup, Some(Popup::Audience(_))) {
        return super::postopts::draw(f, app, body);
    }
    if matches!(app.popup, Some(Popup::Leader(..))) {
        return super::keymap::draw(f, app, body);
    }
    if matches!(app.popup, Some(Popup::Help { .. })) {
        return super::keymap::draw_help(f, app, body);
    }
    let t = app.theme.clone();
    let (title, items, w, h): (String, Vec<ListItem>, u16, u16) = match &app.popup {
        Some(Popup::Links { links, .. }) => {
            let width = body.width.saturating_sub(16) as usize;
            let items = links
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("[{}] ", i + 1), t.muted),
                        Span::styled(l.chars().take(width).collect::<String>(), t.body.link),
                    ]))
                })
                .collect();
            ("Links in this post".into(), items, 90, 60)
        }
        Some(Popup::Menu { title, items, .. }) => {
            let items = items
                .iter()
                .map(|(k, label, _)| {
                    ListItem::new(Line::from(vec![
                        Span::styled(format!(" {k}  "), t.accent),
                        Span::styled(label.clone(), t.base),
                    ]))
                })
                .collect();
            (title.clone(), items, 40, 0)
        }
        Some(Popup::Layout {
            adding: Some((slot, _)),
            ..
        }) => {
            let m = app.module().web_id();
            let (cur, _) = widgets::entries(app.layout.as_ref(), m, slot);
            let items = widgets::addable(m, slot, &cur)
                .into_iter()
                .map(|(w, term)| {
                    let note = if term {
                        "terminal only here"
                    } else if widgets::kind(w.id) == Kind::WebOnly {
                        "web only"
                    } else {
                        ""
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(format!(" {}  ", w.label), t.base),
                        Span::styled(note, t.muted),
                    ]))
                })
                .collect();
            let name = widgets::EDIT_SLOTS
                .iter()
                .find(|s| s.0 == *slot)
                .map_or("", |s| s.1);
            (format!("Add to {name}"), items, 60, 70)
        }
        Some(Popup::Layout { .. }) => {
            let m = app.module().web_id();
            let items = app
                .layout_rows()
                .into_iter()
                .map(|(slot, at)| {
                    let (cur, saved) = widgets::entries(app.layout.as_ref(), m, slot);
                    match at {
                        None => {
                            let name = widgets::EDIT_SLOTS
                                .iter()
                                .find(|s| s.0 == slot)
                                .map_or(slot, |s| s.1);
                            let state = match (saved, cur.is_empty()) {
                                (false, _) => "  defaults",
                                (true, true) => "  emptied",
                                (true, false) => "",
                            };
                            ListItem::new(Line::from(vec![
                                Span::styled(name, t.accent),
                                Span::styled(state, t.muted),
                            ]))
                        }
                        Some(i) => {
                            let e = &cur[i];
                            let id = widgets::entry_id(e).unwrap_or("?");
                            let def = widgets::def(id);
                            let label = def.map_or(id, |w| w.label);
                            let width = match def {
                                Some(d) if slot != "right" => {
                                    format!("{}  ", widgets::span_label(widgets::span(e, d)))
                                }
                                _ => String::new(),
                            };
                            ListItem::new(Line::from(vec![
                                Span::styled(format!("   {label}  "), t.base),
                                Span::styled(width, t.muted),
                                Span::styled(widgets::note(e, m), t.muted),
                            ]))
                        }
                    }
                })
                .collect();
            (
                format!("Edit layout · {}", app.module().label()),
                items,
                60,
                80,
            )
        }
        Some(
            Popup::Settings(_)
            | Popup::Palette(_)
            | Popup::Recipients(_)
            | Popup::Audience(_)
            | Popup::Leader(..)
            | Popup::Help { .. },
        )
        | None => return,
    };
    let area = if h == 0 {
        // A menu: just tall and wide enough for its entries, centred.
        let height = (items.len() as u16 + 2).min(body.height);
        let width = (body.width * w / 100).max(30).min(body.width);
        Rect {
            x: body.x + (body.width - width) / 2,
            y: body.y + (body.height - height) / 2,
            width,
            height,
        }
    } else {
        centered(body, w, h)
    };
    f.render_widget(Clear, area);
    let block = popup(app, title);
    if items.is_empty() {
        f.render_widget(
            Paragraph::new(match app.popup {
                Some(Popup::Layout { .. }) => "Nothing left to add here.",
                _ => "This post has no links.",
            })
            .style(t.base)
            .block(block),
            area,
        );
        return;
    }
    let list = List::new(items)
        .block(block)
        .style(t.base)
        .highlight_style(t.raised)
        .highlight_symbol(Span::styled("▌", t.accent))
        .highlight_spacing(ratatui::widgets::HighlightSpacing::Always);
    match &mut app.popup {
        Some(Popup::Links { list: st, .. })
        | Some(Popup::Menu { list: st, .. })
        | Some(Popup::Layout {
            adding: Some((_, st)),
            ..
        })
        | Some(Popup::Layout { list: st, .. }) => f.render_stateful_widget(list, area, st),
        Some(
            Popup::Settings(_)
            | Popup::Palette(_)
            | Popup::Recipients(_)
            | Popup::Audience(_)
            | Popup::Leader(..)
            | Popup::Help { .. },
        )
        | None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_packs_twelfths_and_widens_when_narrow() {
        // Wide: four quarters on a row, then a full-width one.
        assert_eq!(
            grid(&[3, 3, 3, 3, 12], 120),
            [vec![(0, 3), (1, 3), (2, 3), (3, 3)], vec![(4, 12)]]
        );
        // 80 cells hold three: quarters become thirds; a 9 leaves no room.
        assert_eq!(
            grid(&[3, 3, 3, 9, 3], 80),
            [vec![(0, 4), (1, 4), (2, 4)], vec![(3, 9)], vec![(4, 4)]]
        );
        // Too narrow for two: everything full width.
        assert_eq!(grid(&[6, 6], 40), [vec![(0, 12)], vec![(1, 12)]]);
    }

    #[test]
    fn columns_follow_the_web_breakpoints() {
        let at = |w: u16, nav: bool, side: bool| columns(Rect::new(0, 0, w, 40), nav, side);
        let c = at(200, false, false);
        assert_eq!(
            (c.nav.unwrap().width, c.main.width, c.side.unwrap().width),
            (NAV_W, 200 - NAV_W - SIDE_W - 2, SIDE_W)
        );
        // A blank column on each side of the main column.
        assert_eq!(c.main.x, NAV_W + 1);
        let c = at(120, false, false);
        assert!(c.nav.is_some() && c.side.is_none());
        assert_eq!(c.main.width, 120 - NAV_W - 1);
        // Hidden widgets open as a drawer over the content's right edge.
        let side = at(120, false, true).side.unwrap();
        assert_eq!((side.x, side.width), (120 - SIDE_W, SIDE_W));
        let c = at(80, false, false);
        assert!(c.nav.is_none() && c.side.is_none());
        assert_eq!(c.main.width, 80);
        let nav = at(80, true, false).nav.unwrap();
        assert_eq!((nav.x, nav.width), (0, NAV_W));
        assert_eq!(
            at(20, false, true).side.unwrap().width,
            20,
            "never wider than the screen"
        );
    }

    fn png(path: &std::path::Path, w: u32, h: u32) {
        image::RgbaImage::from_pixel(w, h, image::Rgba([200, 100, 50, 255]))
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    #[test]
    fn images_are_bounded_and_fit_the_width() {
        let dir = std::env::temp_dir().join(format!("solidified-tui-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let picker = ratatui_image::picker::Picker::halfblocks();

        let ok = dir.join("ok.img");
        png(&ok, 400, 200);
        let p =
            load_image(&picker, &ok, Size::new(30, IMAGE_ROWS), false).expect("normal image loads");
        assert!(p.size().width <= 30 && p.size().height <= IMAGE_ROWS);

        // A cover fills its box whatever its shape (fitted it would be a
        // narrow strip: 800×100 in 34×7 cells is 34 wide but 2 rows).
        let cover = dir.join("cover.img");
        png(&cover, 800, 100);
        let fitted = load_image(&picker, &cover, Size::new(34, 7), false).unwrap();
        assert!(fitted.size().height < 7);
        let filled = load_image(&picker, &cover, Size::new(34, 7), true).unwrap();
        assert_eq!(filled.size(), Size::new(34, 7));

        let wide = dir.join("wide.img");
        png(&wide, 5000, 4);
        assert!(
            load_image(&picker, &wide, Size::new(30, IMAGE_ROWS), false).is_none(),
            "over the 4096px limit"
        );

        let junk = dir.join("junk.img");
        std::fs::write(&junk, b"<html>not an image</html>").unwrap();
        assert!(load_image(&picker, &junk, Size::new(30, IMAGE_ROWS), false).is_none());
        assert!(
            load_image(
                &picker,
                &dir.join("missing.img"),
                Size::new(30, IMAGE_ROWS),
                false
            )
            .is_none()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
