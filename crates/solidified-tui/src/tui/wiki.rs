//! The wiki page (the web's `wiki` module, hub addon `wiki`): the channel's
//! wikis, then one wiki's pages beside the selected page, from
//! `GET /spa/wiki/:nick[/:wiki[/:page]]` (hub docs `wikis`, `wiki:<wiki>`,
//! `wikipage:<wiki>/<page>`, fetched by the daemon while shown). Pages are
//! written in the post composer (draft slot `wiki:<wiki>/<page>`, url names)
//! and saved through the outbox; queued changes show until they're sent.

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::Value;
use solidified_api::{wiki_name_decode, wiki_name_encode};
use solidified_render::{Options, render};
use solidified_store::{Action, OutboxKind};

use super::windows::{MenuAct, Popup};
use super::{App, Mode, edit_key, editor};

const SLOT: &str = "wiki:";

/// Where the wiki page is.
#[derive(Debug, Clone)]
pub struct Wiki {
    /// The open wiki's url name; `None` lists the wikis.
    pub wiki: Option<String>,
    pub sel: usize,
    /// Reader scroll (rows).
    pub scroll: u16,
    /// A name being typed: a new wiki (on the list) or a new page.
    pub input: Option<editor::Editor>,
}

impl Wiki {
    pub fn new() -> Self {
        Wiki {
            wiki: None,
            sel: 0,
            scroll: 0,
            input: None,
        }
    }

    /// The hub docs this view shows.
    pub fn docs(&self, app: &App) -> Vec<String> {
        match &self.wiki {
            None => vec!["wikis".into()],
            Some(w) => {
                let mut d = vec![format!("wiki:{w}")];
                let pages = pages(app, w);
                if let Some(p) = pages.get(self.sel.min(pages.len().saturating_sub(1)))
                    && p.note != "queued"
                {
                    d.push(format!("wikipage:{w}/{}", p.url));
                }
                d
            }
        }
    }
}

/// The wiki and page (url names) a composer slot saves.
pub fn of_slot(slot: &str) -> Option<(&str, &str)> {
    slot.strip_prefix(SLOT)?.split_once('/')
}

fn doc(app: &App, name: &str) -> Option<Value> {
    app.acct()
        .and_then(|a| app.store.doc(a, &format!("w:{name}")).ok().flatten())
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
}

/// A wiki or page row, and its pending state ("" when synced).
#[derive(Debug, Clone)]
pub struct Entry {
    pub url: String,
    pub name: String,
    /// Wikis: format and audience; pages: unused.
    pub detail: String,
    pub note: &'static str,
}

/// The channel's wikis, then ones queued for creation.
pub fn wikis(app: &App) -> Vec<Entry> {
    let mut out: Vec<Entry> = doc(app, "wikis")
        .and_then(|d| d["wikis"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|w| {
            let s = |k: &str| w[k].as_str().unwrap_or("").to_owned();
            let mut detail = format_label(&s("mime_type")).to_owned();
            if w["is_private"].as_bool() == Some(true) {
                detail.push_str(" · 🔒");
            }
            Entry {
                url: s("url_name"),
                name: s("name"),
                detail,
                note: "",
            }
        })
        .collect();
    for r in app
        .acct()
        .map(|a| app.store.outbox_open(a).unwrap_or_default())
        .unwrap_or_default()
    {
        if r.kind == OutboxKind::WikiCreate && !out.iter().any(|w| w.name == r.body) {
            out.push(Entry {
                url: wiki_name_encode(&r.body),
                name: r.body.clone(),
                detail: String::new(),
                note: "queued",
            });
        }
    }
    out
}

/// One wiki's pages (Home first, as the hub lists them), with queued saves
/// and deletes.
pub fn pages(app: &App, wiki: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = doc(app, &format!("wiki:{wiki}"))
        .and_then(|d| d["pages"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|p| Entry {
            url: p["url_name"].as_str().unwrap_or("").to_owned(),
            name: p["name"].as_str().unwrap_or("").to_owned(),
            detail: String::new(),
            note: "",
        })
        .collect();
    let prefix = format!("{wiki}/");
    for r in app
        .acct()
        .map(|a| app.store.outbox_open(a).unwrap_or_default())
        .unwrap_or_default()
    {
        let Some(page) = r.target.strip_prefix(&prefix) else {
            continue;
        };
        let note = match r.kind {
            OutboxKind::WikiSave => "changing",
            OutboxKind::WikiDelete => "deleting",
            _ => continue,
        };
        match out.iter_mut().find(|p| p.url == page) {
            Some(p) => p.note = note,
            None if note == "changing" => out.push(Entry {
                url: page.to_owned(),
                name: wiki_name_decode(page),
                detail: String::new(),
                note: "queued",
            }),
            None => {}
        }
    }
    out
}

/// A page's text and format: a queued save's text, else the fetched page.
/// `None`: not fetched yet.
fn page_text(app: &App, wiki: &str, page: &str) -> Option<(String, String)> {
    let target = format!("{wiki}/{page}");
    let queued = app.acct().and_then(|a| {
        app.store
            .outbox_open(a)
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.kind == OutboxKind::WikiSave && r.target == target)
    });
    let fetched = doc(app, &format!("wikipage:{target}"));
    let mime = fetched
        .as_ref()
        .and_then(|d| d["page"]["mime_type"].as_str().map(str::to_owned))
        .unwrap_or_else(|| wiki_format(app, wiki));
    match (queued, fetched) {
        (Some(r), _) => Some((r.body, mime)),
        (None, Some(d)) => Some((d["raw"].as_str().unwrap_or("").to_owned(), mime)),
        (None, None) => None,
    }
}

/// A wiki's default page format, from its cached page list.
pub fn wiki_format(app: &App, wiki: &str) -> String {
    doc(app, &format!("wiki:{wiki}"))
        .and_then(|d| d["wiki"]["mime_type"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "text/bbcode".into())
}

pub fn format_label(mime: &str) -> &'static str {
    match mime {
        "text/markdown" => "Markdown",
        "text/plain" => "plain text",
        _ => "BBCode",
    }
}

/// The composer heading for a wiki slot.
pub fn heading(app: &App, slot: &str) -> Option<String> {
    let (w, p) = of_slot(slot)?;
    Some(format!(
        "Wiki page \u{201c}{}\u{201d} ({})",
        wiki_name_decode(p),
        format_label(&wiki_format(app, w))
    ))
}

impl App {
    /// Opens the composer on a page, with its text unless a draft is kept.
    fn compose_wiki(&mut self, wiki: &str, page: &str, text: &str) -> Result<()> {
        let slot = format!("{SLOT}{wiki}/{page}");
        if let Some(a) = self.acct().cloned()
            && self.store.draft(&a, &slot)?.is_none_or(|d| d.is_empty())
        {
            self.store.save_draft(&a, &slot, text)?;
        }
        self.compose(Some((slot, String::new())))
    }

    /// Keys of the wiki page.
    pub(super) fn wiki_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Mode::Wiki(v) = &self.mode else {
            return Ok(true);
        };
        let mut v = v.clone();
        let exit = self.wiki_key_in(&mut v, key)?;
        match exit {
            Some(Leave) => self.mode = Mode::Feed,
            _ => {
                if let Mode::Wiki(m) = &mut self.mode {
                    *m = v;
                }
                // Opening a wiki or moving to a page needs its doc.
                if let Some(a) = self.acct().cloned() {
                    self.want_docs(&a);
                }
            }
        }
        Ok(!matches!(exit, Some(Quit)))
    }

    fn wiki_key_in(&mut self, v: &mut Wiki, key: KeyEvent) -> Result<Option<Exit>> {
        if let Some(ed) = &mut v.input {
            match key.code {
                KeyCode::Esc => v.input = None,
                KeyCode::Enter => {
                    let name = ed.text().trim().to_owned();
                    v.input = None;
                    if name.is_empty() {
                        return Ok(None);
                    }
                    match &v.wiki {
                        None => {
                            self.enqueue(Action::WikiCreate { name: name.clone() })?;
                            self.notice = Some(format!("New wiki \u{201c}{name}\u{201d} queued."));
                        }
                        Some(w) => {
                            let w = w.clone();
                            let page = wiki_name_encode(&name);
                            let text = page_text(self, &w, &page).map(|t| t.0).unwrap_or_default();
                            self.compose_wiki(&w, &page, &text)?;
                        }
                    }
                }
                _ => edit_key(ed, key),
            }
            return Ok(None);
        }
        let rows = match &v.wiki {
            None => wikis(self),
            Some(w) => pages(self, w),
        };
        let last = rows.len().saturating_sub(1);
        let cur = rows.get(v.sel.min(last)).cloned();
        let sel = v.sel;
        match key.code {
            KeyCode::Char('q') => return Ok(Some(Quit)),
            KeyCode::Esc => match v.wiki.take() {
                Some(w) => v.sel = wikis(self).iter().position(|x| x.url == w).unwrap_or(0),
                None => return Ok(Some(Leave)),
            },
            KeyCode::Char('j') | KeyCode::Down => v.sel = (sel + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => v.sel = sel.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => v.sel = 0,
            KeyCode::Char('G') | KeyCode::End => v.sel = last,
            KeyCode::Char('J') | KeyCode::PageDown => v.scroll = v.scroll.saturating_add(10),
            KeyCode::Char('K') | KeyCode::PageUp => v.scroll = v.scroll.saturating_sub(10),
            KeyCode::Char('n') | KeyCode::Char('c') => {
                v.input = Some(editor::Editor::single_line(""));
            }
            KeyCode::Char('s') => self.sync_now(),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right if v.wiki.is_none() => match cur {
                Some(w) if w.note.is_empty() => {
                    v.wiki = Some(w.url);
                    v.sel = 0;
                }
                Some(_) => {
                    self.notice = Some("Not created yet: open it once it's on the hub.".into())
                }
                None => {}
            },
            KeyCode::Enter | KeyCode::Char('e') => {
                if let (Some(w), Some(p)) = (v.wiki.clone(), cur) {
                    match page_text(self, &w, &p.url) {
                        _ if p.note == "deleting" => {}
                        Some((text, _)) => self.compose_wiki(&w, &p.url, &text)?,
                        None => self.notice = Some("Not fetched yet.".into()),
                    }
                }
            }
            KeyCode::Char('d') => {
                if let (Some(w), Some(p)) = (v.wiki.clone(), cur) {
                    match p.note {
                        _ if p.url == "Home" => {
                            self.notice = Some("The Home page can't be deleted.".into())
                        }
                        "queued" => {
                            self.notice =
                                Some("Not sent yet: discard it in the outbox instead.".into())
                        }
                        "deleting" => {}
                        _ => self.popup = Some(delete_confirm(&w, &p)),
                    }
                }
            }
            _ => {}
        }
        if v.sel != sel {
            v.scroll = 0;
        }
        Ok(None)
    }
}

/// How a key leaves the wiki page.
enum Exit {
    Quit,
    Leave,
}
use Exit::{Leave, Quit};

/// "Delete this page?" (the web asks too).
fn delete_confirm(wiki: &str, p: &Entry) -> Popup {
    let mut list = ListState::default();
    list.select(Some(0));
    Popup::Menu {
        title: format!("Delete the page \u{201c}{}\u{201d}?", p.name),
        items: vec![
            ('n', "Keep it".into(), MenuAct::Nothing),
            (
                'y',
                "Delete it".into(),
                MenuAct::ConfirmDeleteWikiPage(wiki.to_owned(), p.url.clone()),
            ),
        ],
        list,
    }
}

/// The page: the wikis, or a wiki's pages beside the selected page.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Wiki(v) = &app.mode else {
        return;
    };
    let v = v.clone();
    let title = match &v.wiki {
        None => "Wiki".to_owned(),
        Some(w) => format!("Wiki · {}", wiki_name_decode(w)),
    };
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, &title, focused).style(t.base);
    let mut inner = b.inner(area);
    f.render_widget(b, area);

    if let Some(ed) = &v.input {
        let [rest, sep, line] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        inner = rest;
        let label = if v.wiki.is_none() {
            "New wiki name: "
        } else {
            "Page name (an existing one opens it): "
        };
        let w = line.width.saturating_sub(label.len() as u16 + 2) as usize;
        let mut ed = ed.clone();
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
        f.set_cursor_position((
            line.x + 2 + label.chars().count() as u16 + cur.1 as u16,
            line.y,
        ));
    }

    let rows = match &v.wiki {
        None => wikis(app),
        Some(w) => pages(app, w),
    };
    if rows.is_empty() {
        let fetched = doc(
            app,
            &v.wiki
                .as_ref()
                .map_or("wikis".into(), |w| format!("wiki:{w}")),
        )
        .is_some();
        let msg = match (fetched, &v.wiki) {
            (false, _) => "Not fetched yet (the daemon fetches it while this page shows).",
            (true, None) => "No wikis yet. n creates one.",
            (true, Some(_)) => "No pages yet. n writes one.",
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(msg, t.muted),
            ])),
            inner,
        );
        return;
    }
    let sel = v.sel.min(rows.len() - 1);
    let note = |n: &'static str| Span::styled(n, t.warning.add_modifier(Modifier::ITALIC));

    let Some(wiki) = &v.wiki else {
        // The wikis: name, then format · audience.
        let grid: Vec<super::draw::GridRow> = rows
            .iter()
            .map(|w| {
                let mut meta = vec![Span::styled(w.detail.clone(), t.muted)];
                if !w.note.is_empty() {
                    meta = vec![note(w.note)];
                }
                super::draw::GridRow::new(vec![
                    Line::from(Span::styled(
                        w.name.clone(),
                        t.base.add_modifier(Modifier::BOLD),
                    )),
                    Line::from(meta),
                ])
            })
            .collect();
        let mut list = ListState::default();
        list.select(focused.then_some(sel));
        super::draw::grid_list(f, app, inner, grid, &mut list, true);
        return;
    };

    // A wiki: its pages beside the selected page, at the measure.
    let [list_area, sep, read_area] = Layout::horizontal([
        Constraint::Percentage(30),
        Constraint::Length(3),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let grid: Vec<super::draw::GridRow> = rows
        .iter()
        .map(|p| {
            let mut l = vec![Span::styled(p.name.clone(), t.base)];
            if !p.note.is_empty() {
                l.push(Span::raw("  "));
                l.push(note(p.note));
            }
            super::draw::GridRow::new(vec![Line::from(l)])
        })
        .collect();
    let mut list = ListState::default();
    list.select(focused.then_some(sel));
    super::draw::grid_list(f, app, list_area, grid, &mut list, false);
    let rule: Vec<Line> = (0..sep.height)
        .map(|_| Line::from(Span::styled(" │ ", t.rule)))
        .collect();
    f.render_widget(Paragraph::new(rule), sep);

    let p = &rows[sel];
    let width = read_area.width.min(super::post::MEASURE);
    let mut lines = vec![Line::from(Span::styled(p.name.clone(), t.body.heading))];
    let Some((text, mime)) = page_text(app, wiki, &p.url) else {
        lines.push(Line::from(Span::styled("Not fetched yet.", t.muted)));
        f.render_widget(Paragraph::new(lines), Rect { width, ..read_area });
        return;
    };
    let mut meta = vec![Span::styled(format_label(&mime), t.muted)];
    if !p.note.is_empty() {
        meta.push(Span::raw("  "));
        meta.push(note(p.note));
    }
    lines.push(Line::from(meta));
    lines.push(Line::raw(""));
    // BBCode through the renderer; Markdown and plain text read fine as typed.
    let mime = if mime == "text/bbcode" {
        mime.as_str()
    } else {
        "text/plain"
    };
    lines.extend(
        render(
            &text,
            mime,
            &Options {
                width: width.max(10),
                reveal: true,
                styles: &t.body,
                colors: app.color != solidified_render::ColorMode::None,
            },
        )
        .lines,
    );
    f.render_widget(
        Paragraph::new(lines)
            .style(t.base)
            .wrap(Wrap { trim: false })
            .scroll((v.scroll, 0)),
        Rect { width, ..read_area },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots() {
        assert_eq!(
            of_slot("wiki:Notes/My(20)page"),
            Some(("Notes", "My(20)page"))
        );
        assert_eq!(of_slot("wiki:Notes"), None);
        assert_eq!(of_slot("note:x"), None);
    }
}
