//! Drawing. Colours come only from `app.theme`; with the `terminal` theme or
//! `NO_COLOR` everything is modifiers (bold, dim, reversed), so state is never
//! conveyed by colour alone.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, Padding, Paragraph, Wrap};
use solidified_render::{Options, plain_text, render};
use solidified_store::{OutboxKind, OutboxState};

use ratatui::layout::Size;
use ratatui_image::{Image, Resize};
use solidified_render::MediaKind;

use super::{App, Daemon, Img, Mode, RENDER_CACHE, lcars};
use crate::ago;
use crate::config::FrameKind;

/// `2026-11-22 17:17:44` → `2026-11-22 17:17`.
fn short_time(ts: &str) -> &str {
    ts.get(..16).unwrap_or(ts)
}

fn count(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn one_line(s: &str, max: usize) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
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

/// A content panel: bordered in the plain frame, a bare titled area in LCARS
/// (where the chrome already frames everything and labels are upper-case).
pub(super) fn panel(app: &App, title: &str) -> Block<'static> {
    let t = &app.theme;
    if app.lcars_drawn {
        Block::new()
            .title(Span::styled(title.to_uppercase(), t.title))
            .padding(Padding::left(1))
    } else {
        Block::bordered()
            .border_style(t.border)
            .title(Span::styled(format!(" {title} "), t.title))
    }
}

/// Pop-ups are always bordered, in the focus colour, on the base background.
fn popup(app: &App, title: String) -> Block<'static> {
    Block::bordered()
        .border_style(app.theme.border_focus)
        .style(app.theme.base)
        .title(Span::styled(
            if app.lcars_drawn {
                format!(" {} ", title.to_uppercase())
            } else {
                format!(" {title} ")
            },
            app.theme.title,
        ))
}

pub(super) fn key_hint(app: &App) -> String {
    match &app.mode {
        Mode::Feed => {
            let mut k = " c post  r reply  l like  n notifications  o outbox  s sync  \
                         J/K scroll  v reveal  L links  S sort  C chat  F files  P people  t theme  f frame  q quit"
                .to_owned();
            if app.accounts.len() > 1 {
                k.push_str("  Tab account");
            }
            k
        }
        Mode::Compose { target, .. } => {
            let tab = if target.is_none() {
                "  Tab title/body"
            } else {
                ""
            };
            format!(
                " Ctrl+S send  Esc close (keeps a draft){tab}  Ctrl+P preview  Ctrl+W/U/K delete"
            )
        }
        Mode::Outbox { .. } => " Enter retry  d discard (text goes to drafts)  Esc back".into(),
        Mode::Notifications { .. } => {
            " Enter mark read + go to post  a mark all read  Esc back".into()
        }
        Mode::Links { .. } => " Enter or 1-9 open in browser  Esc back".into(),
        Mode::Files { .. } => " D confirm held deletes  j/k scroll  Esc back".into(),
        Mode::Thread { .. } => {
            " j/k select  r reply  l like  J/K scroll  v reveal  L links  Esc back".into()
        }
        Mode::Chat { .. } => " Enter open room  j/k move  Esc back".into(),
        Mode::ChatRoom { .. } => " Enter send  PgUp/PgDn scroll  Esc rooms".into(),
        Mode::Connections { input: Some(_), .. } => " Enter send request  Esc cancel".into(),
        Mode::Connections { .. } => {
            " Enter their posts  a approve  n connect to…  f filter  j/k move  Esc back".into()
        }
    }
}

/// Daemon state, counts and the current notice.
pub(super) fn status_spans(app: &App, base: Style) -> Vec<Span<'static>> {
    let t = &app.theme;
    let bold = base.add_modifier(Modifier::BOLD);
    let mut spans: Vec<Span> = vec![Span::styled(" ", base)];
    match &app.daemon {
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
    if app.unread > 0 {
        spans.push(Span::styled(format!(" · {} unread (n)", app.unread), bold));
    }
    if app.queued > 0 {
        spans.push(Span::styled(format!(" · {} queued", app.queued), base));
    }
    if app.failed > 0 {
        spans.push(Span::styled(
            format!(" · {} FAILED (o)", app.failed),
            bold.patch(t.danger),
        ));
    }
    if let Some(n) = &app.notice {
        spans.push(Span::styled(format!("  │  {n}"), base));
    }
    spans
}

pub(super) fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    f.render_widget(Block::new().style(app.theme.base), area);

    let body = match app.frame {
        FrameKind::Lcars => lcars::chrome(f, app, area),
        FrameKind::Plain => None,
    };
    app.lcars_drawn = body.is_some();
    let body = body.unwrap_or_else(|| plain_chrome(f, app, area));

    if matches!(app.mode, Mode::Thread { .. }) {
        draw_thread(f, app, body);
    } else {
        draw_feed(f, app, body);
    }
    draw_overlay(f, app, body);
}

fn plain_chrome(f: &mut Frame, app: &App, area: Rect) -> Rect {
    let [header, body, status, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let who = app
        .acct()
        .map(|a| format!("{} on {}", a.channel, a.hub))
        .unwrap_or_else(|| "no account".into());
    f.render_widget(
        Line::from(vec![
            Span::styled(" utsukta ", app.theme.selected.add_modifier(Modifier::BOLD)),
            Span::styled(
                match &app.author_filter {
                    Some((_, name)) => format!(
                        "  Feed · posts by {name} (Esc shows all) · {}",
                        app.rows.len()
                    ),
                    None => format!("  Feed · {who} · {} posts", app.rows.len()),
                },
                app.theme.base,
            ),
        ]),
        header,
    );
    f.render_widget(Line::from(status_spans(app, app.theme.base)), status);
    f.render_widget(Line::from(key_hint(app)).style(app.theme.muted), keys);
    body
}

/// Most nesting levels drawn; deeper replies stay at this indent.
const MAX_DEPTH: usize = 6;

/// A post and its comments. Each comment is indented by one `│ ` bar per
/// reply level; the selected one is marked by `▌` and the selection style.
fn draw_thread(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let Mode::Thread { entries, sel, .. } = &app.mode else {
        return;
    };
    let (entries, sel) = (entries.clone(), *sel);
    let block = panel(
        app,
        &format!(
            "Thread · {}",
            count(entries.len() as u32 - 1, "comment", "comments")
        ),
    );
    let inner = block.inner(body);

    let mut lines: Vec<Line> = Vec::new();
    let mut sel_line = 0;
    for (i, (it, depth)) in entries.iter().enumerate() {
        let d = (*depth).min(MAX_DEPTH);
        let bars = |extra: &str| -> Vec<Span<'static>> {
            let mut v: Vec<Span> = (1..=d).map(|_| Span::styled("│ ", t.muted)).collect();
            if !extra.is_empty() {
                v.push(Span::styled(extra.to_owned(), t.muted));
            }
            v
        };
        if i == sel {
            sel_line = lines.len();
        }
        // Header: author, time, counts and state as text (not colour alone).
        let mut head = bars("");
        let selected = i == sel;
        head.push(Span::styled(if selected { "▌" } else { " " }, t.accent));
        let name_style = if selected {
            t.selected
        } else {
            t.base.add_modifier(Modifier::BOLD)
        };
        head.push(Span::styled(it.author_name.clone(), name_style));
        head.push(Span::styled(
            format!("  {}", short_time(&it.created)),
            t.muted,
        ));
        if it.like_count > 0 {
            head.push(Span::styled(
                format!("  {}", count(it.like_count, "like", "likes")),
                t.muted,
            ));
        }
        if it.viewer_liked {
            head.push(Span::styled("  ♥ liked", t.accent));
        }
        match it.local_state.as_str() {
            "pending" => head.push(Span::styled(
                "  queued",
                t.warning.add_modifier(Modifier::ITALIC),
            )),
            "failed" => head.push(Span::styled("  FAILED", t.danger)),
            _ => {}
        }
        lines.push(Line::from(head));
        if i == 0 && !it.title.is_empty() {
            lines.push(Line::from(Span::styled(it.title.clone(), t.body.heading)));
        }

        let indent = d * 2 + 1;
        let width = inner.width.saturating_sub(indent as u16).max(10);
        let key = (it.uuid.clone(), it.edited.clone(), width, app.reveal);
        if !app.cache.contains_key(&key) {
            if app.cache.len() >= RENDER_CACHE {
                app.cache.clear();
            }
            let r = render(
                &it.body,
                &it.mimetype,
                &Options {
                    width,
                    reveal: app.reveal,
                    styles: &t.body,
                    colors: app.color != solidified_render::ColorMode::None,
                },
            );
            app.cache.insert(key.clone(), r);
        }
        let rendered = &app.cache[&key];
        if selected {
            app.links = rendered.links.clone();
        }
        for l in &rendered.lines {
            let mut spans = bars(" ");
            spans.extend(l.spans.iter().cloned());
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(bars("")));
    }

    // Keep the selection in view when it moves; manual J/K scrolling sticks.
    let height = inner.height as usize;
    if let Mode::Thread { scroll, fitted, .. } = &mut app.mode {
        if *fitted != Some(sel) {
            let top = *scroll as usize;
            if sel_line < top || sel_line + 2 > top + height {
                *scroll = sel_line.saturating_sub(height / 4) as u16;
            }
            *fitted = Some(sel);
        }
        let max = lines.len().saturating_sub(height) as u16;
        *scroll = (*scroll).min(max);
        let s = *scroll;
        f.render_widget(
            Paragraph::new(lines)
                .style(t.base)
                .scroll((s, 0))
                .block(block),
            body,
        );
    }
}

fn draw_feed(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    if app.rows.is_empty() {
        let msg = if app.accounts.is_empty() {
            "No accounts. Run `utsukta login`."
        } else {
            "No cached posts. Press s to sync, or c to write one."
        };
        f.render_widget(
            Paragraph::new(msg)
                .style(t.base)
                .block(panel(app, &format!("Network · {}", app.sort.label()))),
            body,
        );
        return;
    }

    // Side by side when there is room, stacked on narrow terminals. LCARS puts
    // a coloured rule between the panes instead of borders.
    let wide = body.width >= 100;
    let (list_area, preview_area) = match (wide, app.lcars_drawn) {
        (true, true) => {
            let [l, sep, p] = Layout::horizontal([
                Constraint::Percentage(45),
                Constraint::Length(1),
                Constraint::Fill(1),
            ])
            .areas(body);
            f.render_widget(
                Block::new().style(Style::new().bg(t.frame[3 % t.frame.len()])),
                sep,
            );
            (l, p)
        }
        (true, false) => {
            let [l, p] =
                Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                    .areas(body);
            (l, p)
        }
        (false, _) => {
            let [l, p] = Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)])
                .areas(body);
            (l, p)
        }
    };

    let width = list_area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|r| {
            let summary = if r.title.is_empty() {
                plain_text(&r.body)
            } else {
                r.title.clone()
            };
            let mut meta = vec![
                Span::styled(r.author_name.clone(), t.base.add_modifier(Modifier::BOLD)),
                // Under "newest posts" show when the post was written, else its last activity.
                Span::styled(
                    format!(
                        "  {}",
                        short_time(if app.sort == solidified_store::Sort::Newest {
                            &r.created
                        } else {
                            &r.commented
                        })
                    ),
                    t.muted,
                ),
            ];
            if r.comment_count > 0 {
                meta.push(Span::styled(
                    format!("  {}", count(r.comment_count, "reply", "replies")),
                    t.muted,
                ));
            }
            if r.viewer_liked {
                meta.push(Span::styled("  ♥ liked", t.accent));
            }
            match r.local_state.as_str() {
                "pending" => meta.push(Span::styled(
                    "  queued",
                    t.warning.add_modifier(Modifier::ITALIC),
                )),
                "failed" => meta.push(Span::styled("  FAILED", t.danger)),
                _ => {}
            }
            ListItem::new(Text::from(vec![
                Line::from(meta),
                Line::from(Span::styled(
                    format!("  {}", one_line(&summary, width)),
                    t.base,
                )),
            ]))
        })
        .collect();
    f.render_stateful_widget(
        List::new(items)
            .block(panel(app, &format!("Network · {}", app.sort.label())))
            .highlight_style(t.selected)
            .highlight_symbol("▌"),
        list_area,
        &mut app.list,
    );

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
    let inner = block.inner(preview_area);
    let key = (r.uuid.clone(), r.edited.clone(), inner.width, app.reveal);
    if !app.cache.contains_key(&key) {
        if app.cache.len() >= RENDER_CACHE {
            app.cache.clear();
        }
        let rendered = render(
            &r.body,
            &r.mimetype,
            &Options {
                width: inner.width.max(10),
                reveal: app.reveal,
                styles: &t.body,
                colors: app.color != solidified_render::ColorMode::None,
            },
        );
        app.cache.insert(key.clone(), rendered);
    }
    let rendered = &app.cache[&key];
    app.links = rendered.links.clone();

    let mut lines: Vec<Line> = Vec::new();
    if !r.title.is_empty() {
        lines.push(Line::from(Span::styled(r.title.clone(), t.body.heading)));
    }
    lines.push(Line::from(vec![
        Span::styled(r.author_name.clone(), t.base.add_modifier(Modifier::BOLD)),
        Span::styled(format!(" <{}>", r.author_addr), t.muted),
    ]));
    let mut meta = format!(
        "posted {} UTC · {} · {}",
        short_time(&r.created),
        count(r.comment_count, "reply", "replies"),
        count(r.like_count, "like", "likes")
    );
    if r.viewer_liked {
        meta.push_str(" (incl. you)");
    }
    if !rendered.links.is_empty() {
        meta.push_str(&format!(
            " · {} (L)",
            count(rendered.links.len() as u32, "link", "links")
        ));
    }
    lines.push(Line::from(Span::styled(meta, t.muted)));
    lines.push(Line::default());
    let header = lines.len();
    let media = rendered.media.clone();
    lines.extend(rendered.lines.iter().cloned());

    // Inline images: reserve rows under each placeholder, draw after the text.
    let mut slots: Vec<(usize, (String, u16))> = Vec::new();
    let mut inserted = 0;
    for m in media.iter().filter(|m| m.kind == MediaKind::Image) {
        let key = (m.url.clone(), inner.width);
        if !app.images.contains_key(&key) {
            let path = crate::media::path_for(&app.media_dir, &m.url);
            let img = app
                .picker
                .as_ref()
                .and_then(|p| load_image(p, &path, inner.width))
                .map_or(Img::Unavailable, Img::Ready);
            app.images.insert(key.clone(), img);
        }
        if let Some(Img::Ready(p)) = app.images.get(&key) {
            let at = header + m.line + inserted + 1;
            let rows = p.size().height as usize;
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
    f.render_widget(
        Paragraph::new(lines)
            .style(t.base)
            .scroll((app.scroll, 0))
            .block(panel(app, &title)),
        preview_area,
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
}

/// Tallest inline image, in rows.
const IMAGE_ROWS: u16 = 14;

/// Decodes a cached image, bounded, and resizes it to the cell area at once:
/// the full-resolution bitmap lives only for the duration of this call.
fn load_image(
    picker: &ratatui_image::picker::Picker,
    path: &std::path::Path,
    width: u16,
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
    let img = reader.decode().ok()?;
    // Recently viewed: keep it through the cache's LRU pruning.
    if let Ok(f) = std::fs::File::options().write(true).open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    picker
        .new_protocol(img, Size::new(width, IMAGE_ROWS), Resize::Fit(None))
        .ok()
}

/// The composer: optional title row, the body editor (word-wrapped, real
/// terminal cursor), and with Ctrl+P a rendered preview beside it.
fn draw_compose(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let colors = app.color != solidified_render::ColorMode::None;
    let Mode::Compose { target, .. } = &app.mode else {
        return;
    };
    let heading = match target {
        Some((_, who)) => format!("Reply to {who}"),
        None => "New post (BBCode)".into(),
    };
    let block = popup(app, heading);
    let area = centered(area, 90, 80);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let Mode::Compose {
        target,
        title,
        body,
        title_focus,
        preview,
        ..
    } = &mut app.mode
    else {
        return;
    };

    let mut rest = inner;
    if target.is_none() {
        let [trow, sep, b] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(inner);
        let label = "Title: ";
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
    if !*title_focus {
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
    let area = centered(body, 70, 60);
    let Mode::Chat { rooms, .. } = &app.mode else {
        return;
    };
    let items: Vec<ListItem> = rooms
        .iter()
        .map(|r| {
            let expire = if r.expire > 0 {
                format!("messages kept {} min", r.expire)
            } else {
                "messages kept".into()
            };
            ListItem::new(Line::from(vec![
                Span::styled(r.name.clone(), t.base.add_modifier(Modifier::BOLD)),
                Span::styled(format!("  {} present · {expire}", r.in_room), t.muted),
            ]))
        })
        .collect();
    let block = popup(app, format!("Chat rooms · {}", items.len()));
    f.render_widget(Clear, area);
    if items.is_empty() {
        f.render_widget(
            Paragraph::new("No rooms cached. Create one on the web (Chatrooms app); with the daemon running they appear here.")
                .wrap(Wrap { trim: true })
                .style(t.base)
                .block(block),
            area,
        );
    } else if let Mode::Chat { list, .. } = &mut app.mode {
        f.render_stateful_widget(
            List::new(items)
                .style(t.base)
                .highlight_style(t.selected)
                .block(block),
            area,
            list,
        );
    }
}

/// Messages bottom-aligned, newest last; queued ones say so in words.
fn draw_chat_room(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let area = centered(body, 90, 90);
    let Mode::ChatRoom {
        room,
        msgs,
        queued,
        presence,
        me,
        scroll,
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
    let block = popup(app, title);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let [log, sep, input_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(3),
    ])
    .areas(inner);
    let width = log.width.saturating_sub(2).max(2) as usize;
    let mut rows: Vec<Line> = Vec::new();
    let mut push = |head: Line<'static>, text: &str, style: Style| {
        rows.push(head);
        for para in text.lines() {
            let chars: Vec<char> = para.chars().collect();
            for (s, e) in super::editor::wrap(&chars, width) {
                rows.push(Line::from(Span::styled(
                    format!("  {}", chars[s..e].iter().collect::<String>()),
                    style,
                )));
            }
        }
    };
    for m in msgs {
        let name = if !me.is_empty() && m.author_hash == *me {
            t.accent
        } else {
            t.base
        };
        let head = Line::from(vec![
            Span::styled(m.author_name.clone(), name.add_modifier(Modifier::BOLD)),
            Span::styled(format!("  {}", short_time(&m.created)), t.muted),
        ]);
        push(head, &plain_text(&m.body), t.base);
    }
    for q in queued {
        let state = match q.state {
            OutboxState::Failed => {
                Span::styled(format!("  FAILED: {} (o)", q.last_error), t.danger)
            }
            _ => Span::styled("  sending…", t.muted),
        };
        push(
            Line::from(vec![
                Span::styled("you", t.accent.add_modifier(Modifier::BOLD)),
                state,
            ]),
            &q.body,
            t.muted,
        );
    }
    if rows.is_empty() {
        rows.push(Line::from(Span::styled("No messages yet.", t.muted)));
    }
    let h = log.height as usize;
    let end = rows
        .len()
        .saturating_sub((*scroll).min(rows.len().saturating_sub(h)));
    let start = end.saturating_sub(h);
    f.render_widget(Paragraph::new(rows[start..end].to_vec()).style(t.base), log);
    f.render_widget(
        Line::from(Span::styled("─".repeat(sep.width as usize), t.border)),
        sep,
    );
    if let Mode::ChatRoom { input, .. } = &mut app.mode {
        let (lines, cur) = input.view(
            input_area.width.saturating_sub(2).max(2) as usize,
            input_area.height as usize,
        );
        let text: Vec<Line> = lines
            .into_iter()
            .map(|l| Line::from(format!("> {l}")))
            .collect();
        f.render_widget(Paragraph::new(text).style(t.base), input_area);
        f.set_cursor_position((input_area.x + 2 + cur.1 as u16, input_area.y + cur.0 as u16));
    }
}

/// The connection list, pending requests first. State is text: "PENDING",
/// "forum", "unreachable", never colour alone.
fn draw_connections(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let area = centered(body, 90, 80);
    let Mode::Connections {
        rows,
        filter,
        input,
        ..
    } = &app.mode
    else {
        return;
    };
    let width = area.width.saturating_sub(6) as usize;
    let items: Vec<ListItem> = rows
        .iter()
        .map(|c| {
            let mut head = vec![Span::styled(
                c.name.clone(),
                t.base.add_modifier(Modifier::BOLD),
            )];
            if c.pending {
                head.push(Span::styled(
                    "  PENDING: a to approve",
                    t.warning.add_modifier(Modifier::BOLD),
                ));
            }
            if c.is_forum {
                head.push(Span::styled("  forum", t.accent));
            }
            if c.unreachable {
                head.push(Span::styled("  unreachable", t.danger));
            }
            let detail = format!(
                "  {} · {} · since {}",
                c.address,
                c.network,
                short_time(&c.connected)
            );
            ListItem::new(vec![
                Line::from(head),
                Line::from(Span::styled(
                    detail.chars().take(width).collect::<String>(),
                    t.muted,
                )),
            ])
        })
        .collect();
    let title = format!("Connections · {} · {}", filter.label(), rows.len());
    let has_input = input.is_some();
    let block = popup(app, title);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let [list_area, input_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(if has_input { 2 } else { 0 }),
    ])
    .areas(inner);
    if items.is_empty() {
        f.render_widget(
            Paragraph::new("Nobody here. n connects to someone.").style(t.base),
            list_area,
        );
    } else if let Mode::Connections { list, .. } = &mut app.mode {
        f.render_stateful_widget(
            List::new(items).style(t.base).highlight_style(t.selected),
            list_area,
            list,
        );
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
            Line::from(Span::styled("─".repeat(sep.width as usize), t.border)),
            sep,
        );
        f.render_widget(
            Line::from(vec![
                Span::styled(label, t.muted),
                Span::styled(rows.into_iter().next().unwrap_or_default(), t.base),
            ]),
            line,
        );
        f.set_cursor_position((line.x + label.len() as u16 + cur.1 as u16, line.y));
    }
}

fn draw_overlay(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let list_of = |items: Vec<ListItem<'static>>, block: Block<'static>| {
        List::new(items)
            .block(block)
            .style(t.base)
            .highlight_style(t.selected)
    };
    match &app.mode {
        Mode::Feed | Mode::Thread { .. } => {}
        Mode::Connections { .. } => draw_connections(f, app, body),
        Mode::Chat { .. } => draw_chat_rooms(f, app, body),
        Mode::ChatRoom { .. } => draw_chat_room(f, app, body),
        Mode::Compose { .. } => draw_compose(f, app, body),
        Mode::Outbox { rows, .. } => {
            let area = centered(body, 90, 70);
            let width = area.width.saturating_sub(4) as usize;
            let items: Vec<ListItem> = rows
                .iter()
                .map(|r| {
                    let state = match r.state {
                        OutboxState::Failed => Span::styled("FAILED", t.danger),
                        OutboxState::Unknown => Span::styled("checking", t.warning),
                        OutboxState::RetryWait => Span::styled("retrying", t.warning),
                        OutboxState::Sending => Span::styled("sending", t.accent),
                        _ => Span::styled("queued", t.muted),
                    };
                    let what = match r.kind {
                        OutboxKind::Post => format!("post: {}", plain_text(&r.body)),
                        OutboxKind::Comment => format!("reply: {}", plain_text(&r.body)),
                        OutboxKind::React if r.desired == Some(false) => "unlike".into(),
                        OutboxKind::React => "like".into(),
                        OutboxKind::NotifySeen => "mark notification read".into(),
                        OutboxKind::NotifyAllSeen => "mark all notifications read".into(),
                        OutboxKind::Connect => format!("connect to {}", r.target),
                        OutboxKind::Approve => "approve connection request".into(),
                        OutboxKind::Chat => format!("chat: {}", plain_text(&r.body)),
                    };
                    let mut lines = vec![Line::from(vec![
                        state,
                        Span::styled(
                            format!("  {}", one_line(&what, width.saturating_sub(12))),
                            t.base,
                        ),
                    ])];
                    if !r.last_error.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("  {}", one_line(&r.last_error, width)),
                            t.muted,
                        )));
                    }
                    ListItem::new(lines)
                })
                .collect();
            f.render_widget(Clear, area);
            let block = popup(app, "Outbox".into());
            if items.is_empty() {
                f.render_widget(
                    Paragraph::new("Nothing queued.").style(t.base).block(block),
                    area,
                );
            } else if let Mode::Outbox { list, .. } = &mut app.mode {
                f.render_stateful_widget(list_of(items, block), area, list);
            }
        }
        Mode::Notifications { rows, .. } => {
            let area = centered(body, 90, 80);
            let width = area.width.saturating_sub(6) as usize;
            let items: Vec<ListItem> = rows
                .iter()
                .map(|n| {
                    // Unread is marked by a dot and weight, not colour alone.
                    let (mark, name) = if n.seen {
                        (
                            Span::styled("  ", t.base),
                            Span::styled(n.name.clone(), t.base),
                        )
                    } else {
                        (
                            Span::styled("● ", t.accent.add_modifier(Modifier::BOLD)),
                            Span::styled(n.name.clone(), t.base.add_modifier(Modifier::BOLD)),
                        )
                    };
                    ListItem::new(vec![
                        Line::from(vec![
                            mark,
                            name,
                            Span::styled(format!("  {}", short_time(&n.when)), t.muted),
                        ]),
                        Line::from(Span::styled(
                            format!("  {}", one_line(&n.message, width)),
                            t.base,
                        )),
                    ])
                })
                .collect();
            f.render_widget(Clear, area);
            let block = popup(app, format!("Notifications · {} unread", app.unread));
            if items.is_empty() {
                f.render_widget(
                    Paragraph::new("No notifications yet.")
                        .style(t.base)
                        .block(block),
                    area,
                );
            } else if let Mode::Notifications { list, .. } = &mut app.mode {
                f.render_stateful_widget(list_of(items, block), area, list);
            }
        }
        Mode::Links { links, .. } => {
            let area = centered(body, 90, 60);
            let width = area.width.saturating_sub(8) as usize;
            let items: Vec<ListItem> = links
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("[{}] ", i + 1), t.muted),
                        Span::styled(l.chars().take(width).collect::<String>(), t.body.link),
                    ]))
                })
                .collect();
            f.render_widget(Clear, area);
            let block = popup(app, "Links in this post".into());
            if items.is_empty() {
                f.render_widget(
                    Paragraph::new("This post has no links.")
                        .style(t.base)
                        .block(block),
                    area,
                );
            } else if let Mode::Links { list, .. } = &mut app.mode {
                f.render_stateful_widget(list_of(items, block), area, list);
            }
        }
        Mode::Files { scroll } => {
            let area = centered(body, 90, 80);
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
                                    "  {} DELETES HELD for safety: D to run them",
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
                        Span::styled(format!("  {} ", state.to_uppercase()), t.danger),
                        Span::styled(path, t.base),
                        Span::styled(format!("  {error}"), t.muted),
                    ]));
                }
                lines.push(Line::default());
            }
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .scroll((*scroll, 0))
                    .block(popup(app, "Synced folders".into())),
                area,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(path: &std::path::Path, w: u32, h: u32) {
        image::RgbaImage::from_pixel(w, h, image::Rgba([200, 100, 50, 255]))
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    #[test]
    fn images_are_bounded_and_fit_the_width() {
        let dir = std::env::temp_dir().join(format!("utsukta-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let picker = ratatui_image::picker::Picker::halfblocks();

        let ok = dir.join("ok.img");
        png(&ok, 400, 200);
        let p = load_image(&picker, &ok, 30).expect("normal image loads");
        assert!(p.size().width <= 30 && p.size().height <= IMAGE_ROWS);

        let wide = dir.join("wide.img");
        png(&wide, 5000, 4);
        assert!(
            load_image(&picker, &wide, 30).is_none(),
            "over the 4096px limit"
        );

        let junk = dir.join("junk.img");
        std::fs::write(&junk, b"<html>not an image</html>").unwrap();
        assert!(load_image(&picker, &junk, 30).is_none());
        assert!(load_image(&picker, &dir.join("missing.img"), 30).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
