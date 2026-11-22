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
    match app.mode {
        Mode::Feed => {
            let mut k = " c post  r reply  l like  n notifications  o outbox  s sync  \
                         J/K scroll  v reveal  L links  t theme  f frame  q quit"
                .to_owned();
            if app.accounts.len() > 1 {
                k.push_str("  Tab account");
            }
            k
        }
        Mode::Compose { .. } => " Ctrl+S send  Esc close (keeps a draft)  Enter new line".into(),
        Mode::Outbox { .. } => " Enter retry  d discard (text goes to drafts)  Esc back".into(),
        Mode::Notifications { .. } => {
            " Enter mark read + go to post  a mark all read  Esc back".into()
        }
        Mode::Links { .. } => " Enter or 1-9 open in browser  Esc back".into(),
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

    draw_feed(f, app, body);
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
                format!("  Feed · {who} · {} posts", app.rows.len()),
                app.theme.base,
            ),
        ]),
        header,
    );
    f.render_widget(Line::from(status_spans(app, app.theme.base)), status);
    f.render_widget(Line::from(key_hint(app)).style(app.theme.muted), keys);
    body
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
                .block(panel(app, "Network")),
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
                Span::styled(format!("  {}", short_time(&r.commented)), t.muted),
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
            .block(panel(app, "Network"))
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

fn draw_overlay(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let list_of = |items: Vec<ListItem<'static>>, block: Block<'static>| {
        List::new(items)
            .block(block)
            .style(t.base)
            .highlight_style(t.selected)
    };
    match &app.mode {
        Mode::Feed => {}
        Mode::Compose { target, text } => {
            let area = centered(body, 80, 70);
            let title = match target {
                Some((_, who)) => format!("Reply to {who}"),
                None => "New post (BBCode)".into(),
            };
            let mut txt = Text::from(text.clone()).style(t.base);
            // ponytail: append-only editor (no cursor movement); a real one with the Compose view.
            txt.push_span(Span::styled(
                "▏",
                t.accent.add_modifier(Modifier::SLOW_BLINK),
            ));
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(txt)
                    .wrap(Wrap { trim: false })
                    .block(popup(app, title)),
                area,
            );
        }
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
