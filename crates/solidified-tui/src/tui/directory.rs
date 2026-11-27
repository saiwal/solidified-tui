//! The directory page (the web's `/directory/people` and `/directory/suggest`):
//! channels from `GET /spa/directory` (the hub asks its directory server's
//! `/dirsearch`), as hub docs `directory`, `dir_suggest` and `dir:<search>`,
//! fetched by the daemon while shown. Enter asks to connect (outbox `connect`).

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph};
use serde_json::Value;

use super::windows::{MenuAct, Popup};
use super::{App, Mode, edit_key, editor};

/// What the directory page lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    /// Everyone, newest first (the web's default order).
    All,
    /// The hub's suggestions for us.
    Suggest,
    /// A name or keyword search.
    Search(String),
}

#[derive(Debug, Clone)]
pub struct Dir {
    pub view: View,
    pub sel: usize,
    /// The search being typed.
    pub input: Option<editor::Editor>,
}

impl Dir {
    pub fn new() -> Self {
        Dir {
            view: View::All,
            sel: 0,
            input: None,
        }
    }

    /// The hub doc this view shows.
    pub fn doc(&self) -> String {
        match &self.view {
            View::All => "directory".into(),
            View::Suggest => "dir_suggest".into(),
            View::Search(q) => format!("dir:{q}"),
        }
    }

    /// The header's switcher: everyone, suggestions, and a search while one
    /// is shown; with the selected index.
    fn segments(&self) -> (Vec<String>, usize) {
        let mut segs = vec!["Everyone".to_owned(), "Suggested".to_owned()];
        let sel = match &self.view {
            View::All => 0,
            View::Suggest => 1,
            View::Search(q) => {
                segs.push(format!("\u{201c}{q}\u{201d}"));
                2
            }
        };
        (segs, sel)
    }
}

/// The cached entries of the shown view (`None`: not fetched yet).
fn entries(app: &App, d: &Dir) -> Option<Vec<Value>> {
    let a = app.acct()?;
    let (v, _) = app.store.doc(a, &format!("w:{}", d.doc())).ok().flatten()?;
    Some(
        serde_json::from_str::<Value>(&v)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default(),
    )
}

fn s<'a>(e: &'a Value, k: &str) -> &'a str {
    e[k].as_str().unwrap_or("").trim()
}

impl App {
    /// Keys of the directory page.
    pub(super) fn directory_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Mode::Directory(d) = &self.mode else {
            return Ok(true);
        };
        let mut d = d.clone();
        let rows = entries(self, &d).unwrap_or_default();
        let last = rows.len().saturating_sub(1);
        let mut leave = false;
        if let Some(ed) = &mut d.input {
            match key.code {
                KeyCode::Esc => d.input = None,
                KeyCode::Enter => {
                    let q = ed.text().trim().to_owned();
                    d.input = None;
                    if !q.is_empty() {
                        d.view = View::Search(q);
                        d.sel = 0;
                    }
                }
                _ => edit_key(ed, key),
            }
        } else {
            match key.code {
                KeyCode::Char('q') => return Ok(false),
                KeyCode::Esc if d.view != View::All => {
                    d.view = View::All;
                    d.sel = 0;
                }
                KeyCode::Esc => leave = true,
                KeyCode::Char('j') | KeyCode::Down => d.sel = (d.sel + 1).min(last),
                KeyCode::Char('k') | KeyCode::Up => d.sel = d.sel.saturating_sub(1),
                KeyCode::Char('g') | KeyCode::Home => d.sel = 0,
                KeyCode::Char('G') | KeyCode::End => d.sel = last,
                KeyCode::Char('/') => d.input = Some(editor::Editor::single_line("")),
                KeyCode::Char('f') | KeyCode::Left | KeyCode::Right => {
                    d.view = if d.view == View::Suggest {
                        View::All
                    } else {
                        View::Suggest
                    };
                    d.sel = 0;
                }
                KeyCode::Enter => match rows.get(d.sel.min(last)) {
                    Some(e) if e["is_connected"].as_bool() == Some(true) => {
                        self.notice = Some(format!("Already connected to {}.", s(e, "name")));
                    }
                    Some(e) if !s(e, "address").is_empty() => {
                        self.popup = Some(connect_confirm(e));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if leave {
            self.mode = Mode::Feed;
            return Ok(true);
        }
        if let Mode::Directory(m) = &mut self.mode {
            *m = d;
        }
        // A new view or search needs its doc.
        if let Some(a) = self.acct().cloned() {
            self.want_docs(&a);
        }
        Ok(true)
    }
}

/// "Connect to …?": a connection request goes to someone else, so ask first.
fn connect_confirm(e: &Value) -> Popup {
    let mut list = ListState::default();
    list.select(Some(0));
    Popup::Menu {
        title: format!("Connect to {}?", s(e, "name")),
        items: vec![
            ('n', "Not now".into(), MenuAct::Nothing),
            (
                'y',
                format!("Send a connection request to {}", s(e, "address")),
                MenuAct::ConnectTo(s(e, "address").to_owned()),
            ),
        ],
        list,
    }
}

/// The page: one row per channel on the grid, with its avatar.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Directory(d) = &app.mode else {
        return;
    };
    let d = d.clone();
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, "Directory", focused).style(t.base);
    let mut inner = b.inner(area);
    f.render_widget(b, area);
    let (segs, sel) = d.segments();
    let note = match d.view {
        View::All => "newest first",
        View::Suggest => "",
        View::Search(_) => "Esc shows everyone",
    };
    inner = super::draw::switcher(f, app, inner, &segs, sel, note);

    if let Some(ed) = &d.input {
        let [rest, sep, line] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        inner = rest;
        let label = "Search names and keywords: ";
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

    let rows = entries(app, &d);
    let msg = match &rows {
        None => {
            Some("Not fetched yet (the daemon asks the hub's directory while this page shows).")
        }
        Some(r) if r.is_empty() => Some(match d.view {
            View::Suggest => "No suggestions right now. ← shows everyone.",
            View::Search(_) => "Nobody matches. / searches again, Esc shows all.",
            View::All => "The directory is empty.",
        }),
        _ => None,
    };
    if let Some(msg) = msg {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(msg, t.muted),
            ])),
            inner,
        );
        return;
    }
    let rows = rows.unwrap_or_default();
    let measure = super::post::MEASURE as usize;
    let grid: Vec<super::draw::GridRow> = rows
        .iter()
        .map(|e| {
            let mut head = vec![Span::styled(
                s(e, "name").to_owned(),
                t.base.add_modifier(Modifier::BOLD),
            )];
            // One state per row: connected, or a forum.
            if e["is_connected"].as_bool() == Some(true) {
                head.push(Span::styled(" · ", t.rule));
                head.push(Span::styled("connected", t.accent));
            } else if e["public_forum"].as_bool() == Some(true) {
                head.push(Span::styled(" · ", t.rule));
                head.push(Span::styled("forum", t.muted));
            }
            let mut meta = vec![Span::styled(s(e, "address").to_owned(), t.muted)];
            if !s(e, "location").is_empty() {
                meta.push(Span::styled(" · ", t.rule));
                meta.push(Span::styled(s(e, "location").to_owned(), t.muted));
            }
            let mut lines = vec![Line::from(head), Line::from(meta)];
            let desc: String = s(e, "description").chars().take(measure).collect();
            if !desc.is_empty() {
                lines.push(Line::from(Span::styled(desc, t.base)));
            }
            super::draw::GridRow::person(s(e, "name"), s(e, "photo"), lines)
        })
        .collect();
    let mut list = ListState::default();
    list.select(focused.then_some(d.sel.min(rows.len() - 1)));
    super::draw::grid_list(f, app, inner, grid, &mut list, true);
}
