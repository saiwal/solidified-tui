//! The photos page (the web's `photos` module): the channel's albums
//! (`GET /spa/photos/:nick/albums`, hub doc `photos`), then one album's photos
//! (`…/album/:hash`, doc `album:<hash>`) beside the selected photo, drawn with
//! the terminal's image protocol from the media cache (the daemon fetches an
//! album's 640 px copies when it fetches the album). Titles, descriptions and
//! deletes go through the outbox.

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::Value;
use solidified_store::{Action, OutboxKind};

use super::windows::{MenuAct, Popup};
use super::{App, Mode, edit_key, editor};

#[derive(Debug, Clone)]
pub struct Photos {
    /// The open album: folder hash and name. `None` lists the albums.
    pub album: Option<(String, String)>,
    pub sel: usize,
    /// A title or description being typed: the field, and the text.
    pub input: Option<(&'static str, editor::Editor)>,
}

impl Photos {
    pub fn new() -> Self {
        Photos {
            album: None,
            sel: 0,
            input: None,
        }
    }

    pub fn doc(&self) -> String {
        match &self.album {
            None => "photos".into(),
            Some((h, _)) => format!("album:{h}"),
        }
    }
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

/// The shown list, with queued edits applied and deletes marked (`None`:
/// not fetched yet). Each entry: the JSON, its pending state.
fn rows(app: &App, p: &Photos) -> Option<Vec<(Value, &'static str)>> {
    let a = app.acct()?;
    let (v, _) = app.store.doc(a, &format!("w:{}", p.doc())).ok().flatten()?;
    let mut out: Vec<(Value, &'static str)> = serde_json::from_str::<Value>(&v)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(|v| (v, ""))
        .collect();
    if p.album.is_some() {
        for r in app.store.outbox_open(a).unwrap_or_default() {
            let (id, field) = r.target.split_once('/').unwrap_or((&r.target, ""));
            for (v, note) in out.iter_mut().filter(|(v, _)| s(v, "resource_id") == id) {
                match r.kind {
                    OutboxKind::PhotoEdit => {
                        v[field] = r.body.clone().into();
                        if note.is_empty() {
                            *note = "changing";
                        }
                    }
                    OutboxKind::PhotoDelete => *note = "deleting",
                    _ => {}
                }
            }
        }
    }
    Some(out)
}

/// A photo's name: its title, else its file name.
fn name(v: &Value) -> String {
    match s(v, "title") {
        "" => s(v, "filename").to_owned(),
        t => t.to_owned(),
    }
}

impl App {
    /// Keys of the photos page.
    pub(super) fn photos_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Mode::Photos(p) = &self.mode else {
            return Ok(true);
        };
        let mut p = p.clone();
        let list = rows(self, &p).unwrap_or_default();
        let last = list.len().saturating_sub(1);
        let cur = list.get(p.sel.min(last)).cloned();
        let mut leave = false;
        if let Some((field, ed)) = &mut p.input {
            match key.code {
                KeyCode::Esc => p.input = None,
                KeyCode::Enter => {
                    let (field, value) = (*field, ed.text().trim().to_owned());
                    p.input = None;
                    if let Some((v, _)) = &cur {
                        self.enqueue(Action::PhotoEdit {
                            id: s(v, "resource_id").to_owned(),
                            field: field.into(),
                            value,
                        })?;
                    }
                }
                _ => edit_key(ed, key),
            }
        } else {
            match key.code {
                KeyCode::Char('q') => return Ok(false),
                KeyCode::Esc => match p.album.take() {
                    Some((h, _)) => {
                        let albums = rows(self, &Photos::new()).unwrap_or_default();
                        p.sel = albums
                            .iter()
                            .position(|(v, _)| s(v, "folder") == h)
                            .unwrap_or(0);
                    }
                    None => leave = true,
                },
                KeyCode::Char('j') | KeyCode::Down => p.sel = (p.sel + 1).min(last),
                KeyCode::Char('k') | KeyCode::Up => p.sel = p.sel.saturating_sub(1),
                KeyCode::Char('g') | KeyCode::Home => p.sel = 0,
                KeyCode::Char('G') | KeyCode::End => p.sel = last,
                KeyCode::Char('s') => self.sync_now(),
                KeyCode::Enter | KeyCode::Char('l') if p.album.is_none() => {
                    if let Some((v, _)) = cur {
                        p.album = Some((s(&v, "folder").to_owned(), s(&v, "album").to_owned()));
                        p.sel = 0;
                    }
                }
                KeyCode::Char('t') | KeyCode::Char('D') if p.album.is_some() => {
                    if let Some((v, note)) = &cur
                        && *note != "deleting"
                    {
                        let field = if key.code == KeyCode::Char('t') {
                            "title"
                        } else {
                            "description"
                        };
                        p.input = Some((field, editor::Editor::single_line(s(v, field))));
                    }
                }
                KeyCode::Char('d') if p.album.is_some() => {
                    if let Some((v, note)) = &cur
                        && *note != "deleting"
                    {
                        self.popup = Some(delete_confirm(v));
                    }
                }
                _ => {}
            }
        }
        if leave {
            self.mode = Mode::Feed;
            return Ok(true);
        }
        if let Mode::Photos(m) = &mut self.mode {
            *m = p;
        }
        if let Some(a) = self.acct().cloned() {
            self.want_docs(&a);
        }
        Ok(true)
    }
}

/// "Delete this photo?": it takes every size and the file with it.
fn delete_confirm(v: &Value) -> Popup {
    let mut list = ListState::default();
    list.select(Some(0));
    Popup::Menu {
        title: format!("Delete the photo \u{201c}{}\u{201d}?", name(v)),
        items: vec![
            ('n', "Keep it".into(), MenuAct::Nothing),
            (
                'y',
                "Delete it (all sizes and the file)".into(),
                MenuAct::ConfirmDeletePhoto(s(v, "resource_id").to_owned()),
            ),
        ],
        list,
    }
}

/// The page: albums, or an album's photos beside the selected one.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Photos(p) = &app.mode else {
        return;
    };
    let p = p.clone();
    let title = match &p.album {
        None => "Photos · albums".to_owned(),
        Some((_, n)) => format!("Photos · {n}"),
    };
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, &title, focused).style(t.base);
    let mut inner = b.inner(area);
    f.render_widget(b, area);

    if let Some((field, ed)) = &p.input {
        let [rest, sep, line] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        inner = rest;
        let label = if *field == "title" {
            "Title: "
        } else {
            "Description: "
        };
        let mut ed = ed.clone();
        let w = line.width.saturating_sub(label.len() as u16 + 2) as usize;
        let (rows, cur) = ed.view(w.max(2), 1);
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

    let list = rows(app, &p);
    let msg = match (&list, &p.album) {
        (None, _) => Some("Not fetched yet (the daemon fetches it while this page shows)."),
        (Some(l), None) if l.is_empty() => {
            Some("No albums yet. Photos you add on the web or in a synced folder show here.")
        }
        (Some(l), Some(_)) if l.is_empty() => Some("This album is empty."),
        _ => None,
    };
    if let Some(msg) = msg {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(msg, t.muted),
            ]))
            .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    let list = list.unwrap_or_default();
    let sel = p.sel.min(list.len() - 1);
    let now = chrono::Utc::now().naive_utc();
    let note = |n: &'static str| Span::styled(n, t.warning.add_modifier(Modifier::ITALIC));

    if p.album.is_none() {
        // Albums: cover as the avatar, name, then count · newest.
        let grid: Vec<super::draw::GridRow> = list
            .iter()
            .map(|(v, _)| {
                let n = v["total"].as_i64().unwrap_or(0);
                let meta = format!(
                    "{n} photo{} · {}",
                    if n == 1 { "" } else { "s" },
                    super::post::when(s(v, "created"), now)
                );
                super::draw::GridRow::person(
                    s(v, "album"),
                    s(v, "thumb"),
                    vec![
                        Line::from(Span::styled(
                            s(v, "album").to_owned(),
                            t.base.add_modifier(Modifier::BOLD),
                        )),
                        Line::from(Span::styled(meta, t.muted)),
                    ],
                )
            })
            .collect();
        let mut st = ListState::default();
        st.select(focused.then_some(sel));
        super::draw::grid_list(f, app, inner, grid, &mut st, true);
        return;
    }

    // An album: the photo list, and the selected photo at the measure.
    let [list_area, sep, view] = Layout::horizontal([
        Constraint::Percentage(32),
        Constraint::Length(3),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let grid: Vec<super::draw::GridRow> = list
        .iter()
        .map(|(v, n)| {
            let mut meta = vec![Span::styled(
                super::post::when(s(v, "created"), now),
                t.muted,
            )];
            if v["is_private"].as_bool() == Some(true) {
                meta.push(Span::styled(" · ", t.rule));
                meta.push(Span::styled("🔒", t.muted));
            }
            if !n.is_empty() {
                meta.push(Span::raw("  "));
                meta.push(note(n));
            }
            super::draw::GridRow::new(vec![
                Line::from(Span::styled(name(v), t.base.add_modifier(Modifier::BOLD))),
                Line::from(meta),
            ])
        })
        .collect();
    let mut st = ListState::default();
    st.select(focused.then_some(sel));
    super::draw::grid_list(f, app, list_area, grid, &mut st, true);
    let rule: Vec<Line> = (0..sep.height)
        .map(|_| Line::from(Span::styled(" │ ", t.rule)))
        .collect();
    f.render_widget(Paragraph::new(rule), sep);

    let (v, _) = &list[sel];
    let width = view.width.min(super::post::MEASURE);
    let mut text = vec![Line::from(Span::styled(name(v), t.body.heading))];
    if !s(v, "description").is_empty() {
        text.push(Line::from(Span::styled(
            s(v, "description").to_owned(),
            t.base,
        )));
    }
    let mut meta = vec![Span::styled(s(v, "filename").to_owned(), t.muted)];
    if v["is_nsfw"].as_bool() == Some(true) {
        meta.push(Span::styled(" · ", t.rule));
        meta.push(Span::styled("NSFW", t.warning));
    }
    text.push(Line::from(meta));
    let text_h = (text.len() as u16 + 1).min(view.height);
    let [img, words] = Layout::vertical([Constraint::Fill(1), Constraint::Length(text_h)])
        .areas(Rect { width, ..view });
    let src = s(v, "src");
    let cached = crate::media::path_for(&app.media_dir, src).exists();
    if app.picker.is_none() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "Images are off ([ui] images) or the terminal can't show them.",
                t.muted,
            ))
            .wrap(Wrap { trim: false }),
            img,
        );
    } else if !cached {
        f.render_widget(
            Paragraph::new(Span::styled(
                "Not downloaded yet (the daemon fetches the album's photos).",
                t.muted,
            ))
            .wrap(Wrap { trim: false }),
            img,
        );
    } else {
        super::draw::draw_thumb(f, app, src, img);
    }
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), words);
}
