//! Ctrl+K (the web's command palette, `shared/views/search/CommandPalette.tsx`):
//! jump to any app in the nav, or to a cached post or comment matching the
//! text (the offline search index), or run an action (bound or not; its key
//! is shown). The web also searches the hub's wiki,
//! articles, cards, notes and files; here only what is cached is searched.

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use solidified_render::plain_text;
use solidified_store::ItemRow;

use super::nav::Target;
use super::windows::Popup;
use super::{App, edit_key, editor};

/// Apps shown before anything is typed (the web shows the first 8 too).
const IDLE_APPS: usize = 8;
const POSTS: u32 = 8;

#[derive(Debug, Clone)]
pub struct Palette {
    pub input: editor::Editor,
    pub sel: usize,
    /// Where it was opened: its actions are offered.
    pub stack: Vec<super::keymap::Ctx>,
}

/// What an entry opens.
#[derive(Clone)]
enum Go {
    App(Target),
    Act(&'static str),
    Post(Box<ItemRow>),
}

struct Entry {
    group: &'static str,
    title: String,
    detail: String,
    go: Go,
}

fn entries(app: &App, q: &str, stack: &[super::keymap::Ctx]) -> Vec<Entry> {
    let q = q.trim();
    let ql = q.to_lowercase();
    let mut out: Vec<Entry> = app
        .nav_entries()
        .into_iter()
        .filter(|e| ql.is_empty() || e.label.to_lowercase().contains(&ql))
        .take(if ql.is_empty() { IDLE_APPS } else { usize::MAX })
        .map(|e| Entry {
            group: "Apps",
            title: e.label.clone(),
            detail: match &e.target {
                Target::Web(_) => "↗ web".into(),
                Target::Module(_) => String::new(),
            },
            go: Go::App(e.target.clone()),
        })
        .collect();
    if !ql.is_empty() {
        let acts = app.keymap.palette_actions(stack);
        out.extend(
            acts.into_iter()
                .map(|(act, keys)| (act, super::keymap::label(act), keys))
                .filter(|(act, label, _)| label.to_lowercase().contains(&ql) || act.contains(&ql))
                .take(IDLE_APPS)
                .map(|(act, label, keys)| Entry {
                    group: "Actions",
                    title: label,
                    detail: keys,
                    go: Go::Act(act),
                }),
        );
    }
    if q.chars().count() >= 2
        && let Some(a) = app.acct()
    {
        for it in app.store.search(a, q, POSTS).unwrap_or_default() {
            let text = if it.title.is_empty() {
                plain_text(&it.body)
            } else {
                it.title.clone()
            };
            out.push(Entry {
                group: "Posts",
                title: text
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                detail: it.author_name.clone(),
                go: Go::Post(Box::new(it)),
            });
        }
    }
    out
}

impl App {
    pub(super) fn open_palette(&mut self) {
        let stack = self.contexts();
        self.popup = Some(Popup::Palette(Box::new(Palette {
            input: editor::Editor::single_line(""),
            sel: 0,
            stack,
        })));
    }

    /// Keys while the palette is open. Returns false once it closed.
    pub(super) fn palette_key(&mut self, p: &mut Palette, key: KeyEvent) -> Result<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let n = entries(self, &p.input.text(), &p.stack).len();
        match key.code {
            KeyCode::Esc => return Ok(false),
            KeyCode::Char('k') if ctrl => return Ok(false),
            KeyCode::Down | KeyCode::Tab => p.sel = (p.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('n') if ctrl => p.sel = (p.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::BackTab => p.sel = p.sel.saturating_sub(1),
            KeyCode::Char('p') if ctrl => p.sel = p.sel.saturating_sub(1),
            KeyCode::Enter => {
                let mut all = entries(self, &p.input.text(), &p.stack);
                if p.sel < all.len() {
                    let go = all.swap_remove(p.sel).go;
                    self.notice = None;
                    match go {
                        Go::App(Target::Module(m)) => {
                            self.focus = super::Focus::Main;
                            self.open_module(m)?;
                        }
                        Go::App(Target::Web(url)) => {
                            self.notice = Some(match super::open_url(&url) {
                                Ok(()) => format!("Opened {url} (no terminal view for it)"),
                                Err(e) => format!("Couldn't open {url}: {e}"),
                            });
                        }
                        Go::Act(act) => {
                            self.dispatch(act)?;
                        }
                        Go::Post(it) => {
                            self.focus = super::Focus::Main;
                            self.open_thread(*it)?;
                        }
                    }
                }
                return Ok(false);
            }
            _ => {
                edit_key(&mut p.input, key);
                p.sel = 0;
            }
        }
        Ok(true)
    }
}

/// A centred window: the prompt, a rule, then the entries by group.
pub fn draw(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let Some(Popup::Palette(p)) = &app.popup else {
        return;
    };
    let mut p = (**p).clone(); // the editor's view needs it mutable
    let all = entries(app, &p.input.text(), &p.stack);
    let w = body.width.min(80);
    let rows = all.len() as u16
        + all
            .iter()
            .map(|e| e.group)
            .collect::<std::collections::BTreeSet<_>>()
            .len() as u16;
    let h = (rows + 4).clamp(6, body.height.saturating_sub(2).max(6));
    let area = Rect {
        x: body.x + (body.width - w) / 2,
        y: body.y + body.height.saturating_sub(h) / 4,
        width: w,
        height: h,
    };
    f.render_widget(Clear, area);
    let block = super::draw::block(app, "Go to", true).style(t.base);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [prompt, sep, list] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let (text, cur) = p.input.view(prompt.width.saturating_sub(4) as usize, 1);
    let shown = text.into_iter().next().unwrap_or_default();
    let placeholder = shown.is_empty();
    f.render_widget(
        Line::from(vec![
            Span::styled("  › ", t.accent),
            if placeholder {
                Span::styled("an app, or text in cached posts", t.muted)
            } else {
                Span::styled(shown, t.base)
            },
        ]),
        prompt,
    );
    f.set_cursor_position((prompt.x + 4 + cur.1 as u16, prompt.y));
    f.render_widget(
        Line::from(Span::styled("─".repeat(sep.width as usize), t.rule)),
        sep,
    );
    if all.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled("Nothing matches.", t.muted),
            ])),
            list,
        );
        return;
    }
    let sel = p.sel.min(all.len() - 1);
    let mut lines = Vec::new();
    let mut sel_line = 0;
    let mut group = "";
    for (i, e) in all.iter().enumerate() {
        if e.group != group {
            group = e.group;
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(group, t.muted),
            ]));
        }
        let selected = i == sel;
        if selected {
            sel_line = lines.len();
        }
        let mut l = vec![
            Span::styled(if selected { "▌ " } else { "  " }, t.accent),
            Span::styled(
                e.title
                    .chars()
                    .take((w as usize).saturating_sub(20))
                    .collect::<String>(),
                if selected {
                    t.base.add_modifier(Modifier::BOLD)
                } else {
                    t.base
                },
            ),
        ];
        if !e.detail.is_empty() {
            l.push(Span::styled(" · ", t.rule));
            l.push(Span::styled(e.detail.clone(), t.muted));
        }
        let line = Line::from(l);
        lines.push(if selected {
            super::post::raise(line, list.width, &t)
        } else {
            line
        });
    }
    let scroll = (sel_line as u16).saturating_sub(list.height.saturating_sub(1));
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), list);
}
