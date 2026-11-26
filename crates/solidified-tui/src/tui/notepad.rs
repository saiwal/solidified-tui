//! The notepad page (the web's `notepad` module): private notes from
//! `GET /spa/notes` (hub doc `notes`, fetched by the daemon while the page
//! shows), with queued changes shown from the outbox until they're sent.
//! New and edited notes are written in the post composer (`note:` draft slots).

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::{Value, json};
use solidified_render::{Options, plain_text, render};
use solidified_store::{Action, OutboxKind};

use super::windows::{MenuAct, Popup};
use super::{App, Mode};

/// Composer draft slot of a new note; an edit's is `note:<uuid>`.
pub const SLOT: &str = "note:";

/// The note a composer slot is for: `Some("")` new, `Some(uuid)` an edit.
pub fn of_slot(slot: &str) -> Option<&str> {
    slot.strip_prefix(SLOT)
}

/// A note shown, and its pending state ("" when synced).
#[derive(Debug, Clone)]
pub struct Note {
    pub v: Value,
    pub note: &'static str,
}

impl Note {
    fn uuid(&self) -> &str {
        self.v["uuid"].as_str().unwrap_or("")
    }

    fn body(&self) -> &str {
        self.v["body"].as_str().unwrap_or("")
    }

    fn notebooks(&self) -> Vec<&str> {
        self.v["categories"]
            .as_array()
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    fn matches(&self, q: &str) -> bool {
        let q = q.to_lowercase();
        self.body().to_lowercase().contains(&q)
            || self.notebooks().iter().any(|n| n.to_lowercase() == q)
    }
}

/// Cached notes overlaid with queued changes (new ones first), limited to the
/// search / tag / notebook picked in a widget.
pub fn notes(app: &App) -> Vec<Note> {
    let Some(a) = app.acct() else {
        return Vec::new();
    };
    let doc: Value = app
        .store
        .doc(a, "w:notes")
        .ok()
        .flatten()
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let mut out: Vec<Note> = doc
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|v| Note {
            v: v.clone(),
            note: "",
        })
        .collect();
    let mut new = Vec::new();
    for r in app.store.outbox_open(a).unwrap_or_default() {
        match r.kind {
            OutboxKind::NoteCreate => new.push(Note {
                v: json!({"body": r.body}),
                note: "queued",
            }),
            OutboxKind::NoteEdit => {
                for n in out.iter_mut().filter(|n| n.uuid() == r.target) {
                    n.v["body"] = r.body.clone().into();
                    n.note = "changing";
                }
            }
            OutboxKind::NoteDelete => {
                for n in out.iter_mut().filter(|n| n.uuid() == r.target) {
                    n.note = "deleting";
                }
            }
            _ => {}
        }
    }
    new.reverse();
    new.extend(out);
    if let Some(q) = &app.search {
        new.retain(|n| n.matches(q));
    }
    new
}

impl App {
    /// Opens the composer on a note: a new one, or an edit of `n` (its text
    /// unless a draft of that edit was kept).
    fn compose_note(&mut self, n: Option<&Note>) -> Result<()> {
        let slot = format!("{SLOT}{}", n.map_or("", |n| n.uuid()));
        if let (Some(n), Some(a)) = (n, self.acct().cloned())
            && self.store.draft(&a, &slot)?.is_none_or(|d| d.is_empty())
        {
            self.store.save_draft(&a, &slot, n.body())?;
        }
        self.compose(Some((slot, String::new())))
    }

    pub(super) fn delete_note(&mut self, uuid: String) -> Result<()> {
        self.enqueue(Action::NoteDelete { uuid })
    }

    /// Keys of the notepad page.
    pub(super) fn notepad_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Mode::Notepad { sel } = self.mode else {
            return Ok(true);
        };
        let all = notes(self);
        let cur = all.get(sel.min(all.len().saturating_sub(1))).cloned();
        let mut sel = sel;
        match key.code {
            KeyCode::Char('q') => return Ok(false),
            KeyCode::Esc if self.search.is_some() => {
                self.search = None;
                sel = 0;
            }
            KeyCode::Esc => {
                self.mode = Mode::Feed;
                return Ok(true);
            }
            KeyCode::Char('j') | KeyCode::Down => sel = (sel + 1).min(all.len().saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => sel = sel.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => sel = 0,
            KeyCode::Char('G') | KeyCode::End => sel = all.len().saturating_sub(1),
            KeyCode::Char('n') | KeyCode::Char('c') => self.compose_note(None)?,
            KeyCode::Enter | KeyCode::Char('e') => match &cur {
                Some(n) if !n.uuid().is_empty() && n.note != "deleting" => {
                    self.compose_note(Some(n))?
                }
                Some(_) => self.notice = Some("Not sent yet: edit it once it's on the hub.".into()),
                None => {}
            },
            KeyCode::Char('d') => {
                if let Some(n) = cur.filter(|n| !n.uuid().is_empty() && n.note != "deleting") {
                    self.popup = Some(delete_confirm(&n));
                }
            }
            KeyCode::Char('s') => self.sync_now(),
            _ => {}
        }
        if let Mode::Notepad { sel: s } = &mut self.mode {
            *s = sel;
        }
        Ok(true)
    }
}

/// "Delete this note?" (the web asks too).
fn delete_confirm(n: &Note) -> Popup {
    let mut list = ListState::default();
    list.select(Some(0));
    let first: String = plain_text(n.body()).chars().take(40).collect();
    Popup::Menu {
        title: format!("Delete \u{201c}{}\u{201d}?", first.trim()),
        items: vec![
            (
                'y',
                "Delete it".into(),
                MenuAct::ConfirmDeleteNote(n.uuid().to_owned()),
            ),
            ('n', "Keep it".into(), MenuAct::Nothing),
        ],
        list,
    }
}

/// The page: the note list beside the selected note.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Notepad { sel } = app.mode else {
        return;
    };
    let all = notes(app);
    let sel = sel.min(all.len().saturating_sub(1));
    let title = match &app.search {
        Some(q) => format!("Notepad · \u{201c}{q}\u{201d} (Esc shows all)"),
        None => "Notepad".into(),
    };
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, &title, focused).style(t.base);
    let inner = b.inner(area);
    f.render_widget(b, area);
    if all.is_empty() {
        let fetched = app
            .acct()
            .and_then(|a| app.store.doc(a, "w:notes").ok().flatten())
            .is_some();
        let msg = match (fetched, &app.search) {
            (_, Some(_)) => "No note matches. Esc shows all.",
            (false, _) => "Not fetched yet (the daemon fetches notes while this page shows).",
            (true, _) => "No notes yet. n writes one.",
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
    // The list on the grid (no avatars: notes are yours), the note beside it
    // behind a rule, at the measure.
    let [list_area, sep, note_area] = Layout::horizontal([
        Constraint::Percentage(40),
        Constraint::Length(3),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let w = list_area.width.saturating_sub(super::post::GUTTER + 1) as usize;
    let now = chrono::Utc::now().naive_utc();
    let rows: Vec<super::draw::GridRow> = all
        .iter()
        .map(|n| {
            let first: String = plain_text(n.body())
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .chars()
                .take(w)
                .collect();
            let mut meta = vec![Span::styled(
                super::post::when(n.v["created"].as_str().unwrap_or(""), now),
                t.muted,
            )];
            let books = n.notebooks();
            if !books.is_empty() {
                meta.push(Span::styled(" · ", t.rule));
                meta.push(Span::styled(books.join(", "), t.muted));
            }
            if !n.note.is_empty() {
                meta.push(Span::styled(
                    format!("  {}", n.note),
                    t.warning.add_modifier(Modifier::ITALIC),
                ));
            }
            super::draw::GridRow::new(vec![
                Line::from(Span::styled(first, t.base.add_modifier(Modifier::BOLD))),
                Line::from(meta),
            ])
        })
        .collect();
    let mut list = ListState::default();
    list.select(focused.then_some(sel));
    super::draw::grid_list(f, app, list_area, rows, &mut list, true);
    let rule: Vec<Line> = (0..sep.height)
        .map(|_| Line::from(Span::styled(" │ ", t.rule)))
        .collect();
    f.render_widget(Paragraph::new(rule), sep);
    let width = note_area.width.min(super::post::MEASURE);
    let r = render(
        all[sel].body(),
        "text/bbcode",
        &Options {
            width: width.max(10),
            reveal: true,
            styles: &t.body,
            colors: app.color != solidified_render::ColorMode::None,
        },
    );
    f.render_widget(
        Paragraph::new(r.lines)
            .style(t.base)
            .wrap(Wrap { trim: false }),
        Rect { width, ..note_area },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_and_matching() {
        assert_eq!(of_slot("note:"), Some(""));
        assert_eq!(of_slot("note:abc"), Some("abc"));
        assert_eq!(of_slot("abc"), None);
        let n = Note {
            v: json!({"body": "Buy [b]Milk[/b]", "categories": ["Home"]}),
            note: "",
        };
        assert!(n.matches("milk") && n.matches("home") && !n.matches("hom"));
    }
}
