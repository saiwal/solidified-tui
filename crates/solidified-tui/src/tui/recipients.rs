//! A new direct message's "To:" (the web's `RecipientField` in `NewDmPane`):
//! pick from the connections that granted us `post_mail` (hub doc
//! `dm_recipients`, core's `/acl?type=m`, fetched while the DM stream shows),
//! then write in a composer whose slot is `dm:<hashes as JSON>`.

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use serde_json::Value;

use super::windows::Popup;
use super::{App, edit_key, editor};

#[derive(Debug, Clone)]
pub struct Recipients {
    pub input: editor::Editor,
    pub sel: usize,
    /// `(name, xchan hash)` in the order picked.
    pub to: Vec<(String, String)>,
}

/// The composer slot for a DM to `to`'s hashes.
pub fn slot(to: &[(String, String)]) -> String {
    let hashes: Vec<&str> = to.iter().map(|(_, x)| x.as_str()).collect();
    format!("dm:{}", serde_json::to_string(&hashes).unwrap_or_default())
}

/// The recipients' hashes (as JSON) of a DM composer slot.
pub fn of_slot(slot: &str) -> Option<&str> {
    slot.strip_prefix("dm:")
}

/// The names of a DM slot's recipients, from the cached list (a hash it
/// lacks shows as "someone").
pub fn names(store: &solidified_store::Store, a: &solidified_store::Account, slot: &str) -> String {
    let list: Vec<Value> = store
        .doc(a, "w:dm_recipients")
        .ok()
        .flatten()
        .and_then(|(v, _)| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let hashes: Vec<String> = of_slot(slot)
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    hashes
        .iter()
        .map(|h| {
            list.iter()
                .find(|e| e["xid"] == h.as_str())
                .and_then(|e| e["name"].as_str())
                .unwrap_or("someone")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One row: the "write" action once someone is picked, then people.
enum Row {
    Write,
    Person {
        name: String,
        xid: String,
        link: String,
    },
}

/// `None`: the list isn't fetched yet.
fn rows(app: &App, r: &Recipients) -> Option<Vec<Row>> {
    let a = app.acct()?;
    let (v, _) = app.store.doc(a, "w:dm_recipients").ok().flatten()?;
    let list: Vec<Value> = serde_json::from_str(&v).unwrap_or_default();
    let q = r.input.text().trim().to_lowercase();
    let s = |e: &Value, k: &str| e[k].as_str().unwrap_or("").to_owned();
    let mut out: Vec<Row> = Vec::new();
    if !r.to.is_empty() {
        out.push(Row::Write);
    }
    out.extend(
        list.iter()
            .filter(|e| {
                q.is_empty()
                    || s(e, "name").to_lowercase().contains(&q)
                    || s(e, "link").to_lowercase().contains(&q)
            })
            .map(|e| Row::Person {
                name: s(e, "name"),
                xid: s(e, "xid"),
                link: s(e, "link"),
            }),
    );
    Some(out)
}

impl App {
    /// `c` in the DM stream: who the new message goes to, first.
    pub(super) fn open_recipients(&mut self) {
        self.popup = Some(Popup::Recipients(Box::new(Recipients {
            input: editor::Editor::single_line(""),
            sel: 0,
            to: Vec::new(),
        })));
        if let Some(a) = self.acct().cloned() {
            self.want_docs(&a);
        }
    }

    /// Keys while picking. Returns false once it closed.
    pub(super) fn recipients_key(&mut self, r: &mut Recipients, key: KeyEvent) -> Result<bool> {
        let mut all = rows(self, r).unwrap_or_default();
        let last = all.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc => return Ok(false),
            KeyCode::Down | KeyCode::Tab => r.sel = (r.sel + 1).min(last),
            KeyCode::Up | KeyCode::BackTab => r.sel = r.sel.saturating_sub(1),
            KeyCode::Enter if r.sel < all.len() => match all.swap_remove(r.sel) {
                Row::Write => {
                    let who: Vec<&str> = r.to.iter().map(|(n, _)| n.as_str()).collect();
                    self.popup = None;
                    self.compose(Some((slot(&r.to), who.join(", "))))?;
                    return Ok(false);
                }
                Row::Person { name, xid, .. } => {
                    // Enter adds or removes; the list starts over for the next.
                    match r.to.iter().position(|(_, x)| *x == xid) {
                        Some(i) => {
                            r.to.remove(i);
                        }
                        None => r.to.push((name, xid)),
                    }
                    r.input = editor::Editor::single_line("");
                    r.sel = 0;
                }
            },
            KeyCode::Enter => {}
            _ => {
                edit_key(&mut r.input, key);
                r.sel = usize::from(!r.to.is_empty());
            }
        }
        Ok(true)
    }
}

/// A centred window: "To:" with the picked names and the filter, then rows.
pub fn draw(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme.clone();
    let Some(Popup::Recipients(r)) = &app.popup else {
        return;
    };
    let mut r = (**r).clone(); // the editor's view needs it mutable
    let all = rows(app, &r);
    let n = all.as_ref().map_or(1, Vec::len).max(1) as u16;
    let w = body.width.min(80);
    let h = (n + 4).clamp(6, body.height.saturating_sub(2).max(6));
    let area = Rect {
        x: body.x + (body.width - w) / 2,
        y: body.y + body.height.saturating_sub(h) / 4,
        width: w,
        height: h,
    };
    f.render_widget(Clear, area);
    let block = super::draw::block(app, "New direct message", true).style(t.base);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [prompt, sep, list] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let names: String =
        r.to.iter()
            .map(|(n, _)| format!("{n}, "))
            .collect::<String>();
    let lead = format!("  To: {names}");
    let lead_w = lead.chars().count() as u16;
    let (text, cur) = r
        .input
        .view(prompt.width.saturating_sub(lead_w + 1).max(2) as usize, 1);
    let shown = text.into_iter().next().unwrap_or_default();
    f.render_widget(
        Line::from(vec![
            Span::styled("  To: ", t.muted),
            Span::styled(names, t.accent),
            if shown.is_empty() && r.to.is_empty() {
                Span::styled("type a name", t.muted)
            } else {
                Span::styled(shown, t.base)
            },
        ]),
        prompt,
    );
    f.set_cursor_position((prompt.x + lead_w + cur.1 as u16, prompt.y));
    f.render_widget(
        Line::from(Span::styled("─".repeat(sep.width as usize), t.rule)),
        sep,
    );
    let msg = match &all {
        None => Some("Not fetched yet (the daemon asks the hub while this shows)."),
        Some(a) if a.is_empty() => Some(
            "Nobody to write to: only connections who allow you to send them \
             private messages are listed.",
        ),
        _ => None,
    };
    if let Some(msg) = msg {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                Span::styled(msg, t.muted),
            ]))
            .wrap(ratatui::widgets::Wrap { trim: false }),
            list,
        );
        return;
    }
    let all = all.unwrap_or_default();
    let sel = r.sel.min(all.len() - 1);
    let lines: Vec<Line> = all
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let selected = i == sel;
            let bold = |s| {
                if selected { s } else { t.base }
            };
            let mut l = vec![Span::styled(if selected { "▌ " } else { "  " }, t.accent)];
            match row {
                Row::Write => l.push(Span::styled(
                    "Write the message →",
                    bold(t.accent.add_modifier(Modifier::BOLD)),
                )),
                Row::Person { name, xid, link } => {
                    let picked = r.to.iter().any(|(_, x)| x == xid);
                    l.push(Span::styled(if picked { "✓ " } else { "  " }, t.accent));
                    l.push(Span::styled(
                        name.clone(),
                        bold(t.base.add_modifier(Modifier::BOLD)),
                    ));
                    l.push(Span::styled(" · ", t.rule));
                    l.push(Span::styled(link.clone(), t.muted));
                }
            }
            let line = Line::from(l);
            if selected {
                super::post::raise(line, list.width, &t)
            } else {
                line
            }
        })
        .collect();
    let scroll = (sel as u16).saturating_sub(list.height.saturating_sub(1));
    f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), list);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_carries_the_hashes() {
        let s = slot(&[("A".into(), "h1".into()), ("B".into(), "h/2".into())]);
        assert_eq!(of_slot(&s), Some(r#"["h1","h/2"]"#));
    }
}
