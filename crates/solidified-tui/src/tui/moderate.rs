//! The moderation queue (the web's `moderate` module, `/moderate`):
//! comments, reactions and wall posts from people without permission, held
//! because the channel accepts unsolicited content for moderation
//! (`GET /spa/moderate`, hub doc `moderate`, fetched while the page shows).
//! `a` approves, `d` drops (outbox kind `moderate`); Enter opens what it
//! replies to on the web. Rows with a queued decision are hidden.

use anyhow::Result;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph};
use serde_json::Value;
use solidified_store::{Action, OutboxKind};

use super::draw::GridRow;
use super::{App, Mode};

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

/// Pending items without a queued decision; `None` before the first fetch.
fn rows(app: &App) -> Option<Vec<Value>> {
    let a = app.acct()?;
    let (d, _) = app.store.doc(a, "w:moderate").ok().flatten()?;
    let d: Value = serde_json::from_str(&d).ok()?;
    let queued: Vec<String> = app
        .store
        .outbox_open(a)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.kind == OutboxKind::Moderate)
        .map(|r| r.target)
        .collect();
    Some(
        d.as_array()
            .into_iter()
            .flatten()
            .filter(|i| !queued.contains(&i["iid"].to_string()))
            .cloned()
            .collect(),
    )
}

/// What the item is, in words (`verb` + `is_reply`).
fn what(i: &Value) -> &'static str {
    match s(i, "verb") {
        "Like" => "liked",
        "Dislike" => "disliked",
        "Announce" => "repeated",
        "EmojiReact" => "reacted to",
        _ if i["is_reply"] == true => "commented on",
        _ => "posted on your wall",
    }
}

impl App {
    pub(super) fn moderate_act(&mut self, a: &str) -> Result<bool> {
        let Mode::Moderate(mut sel) = self.mode else {
            return Ok(false);
        };
        let list = rows(self).unwrap_or_default();
        let last = list.len().saturating_sub(1);
        let cur = list.get(sel.min(last));
        match a {
            "moderate.approve" | "item.delete" => {
                if let Some(iid) = cur.and_then(|i| i["iid"].as_i64()) {
                    let approve = a == "moderate.approve";
                    self.enqueue(Action::Moderate { iid, approve })?;
                    self.notice = Some(if approve { "Approved." } else { "Dropped." }.into());
                }
            }
            "list.open" => {
                let url = cur.map(|i| s(&i["target"], "permalink").to_owned());
                if let Some(url) = url.filter(|u| !u.is_empty()) {
                    self.notice = Some(match super::open_url(&url) {
                        Ok(()) => "Opened it on the web.".into(),
                        Err(e) => format!("Couldn't open {url}: {e}"),
                    });
                }
            }
            _ if super::sel_act(&mut sel, last, a) => {}
            _ => return Ok(false),
        }
        if let Mode::Moderate(m) = &mut self.mode {
            *m = sel;
        }
        Ok(true)
    }
}

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Moderate(sel) = app.mode else {
        return;
    };
    let focused = app.focus == super::Focus::Main;
    let blk = super::draw::block(app, "Moderate", focused).style(t.base);
    let inner = blk.inner(area);
    f.render_widget(blk, area);
    let msg = match rows(app) {
        None => "Not fetched yet (the daemon fetches it while this page shows).",
        Some(v) if v.is_empty() => "Nothing is waiting for approval.",
        Some(v) => {
            let grid = v
                .iter()
                .map(|i| {
                    let who = s(&i["author"], "name");
                    let mut lines = vec![Line::from(vec![
                        Span::styled(who.to_owned(), t.base.add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" {} · {}", what(i), s(i, "created")), t.muted),
                    ])];
                    let body = solidified_render::plain_text(s(i, "body"));
                    lines.extend(
                        body.lines()
                            .filter(|l| !l.trim().is_empty())
                            .take(3)
                            .map(|l| Line::from(Span::styled(l.to_owned(), t.base))),
                    );
                    let tg = &i["target"];
                    if tg.is_object() {
                        let title = s(tg, "title");
                        let on = if title.is_empty() {
                            solidified_render::plain_text(s(tg, "body"))
                                .lines()
                                .find(|l| !l.trim().is_empty())
                                .unwrap_or("")
                                .to_owned()
                        } else {
                            title.to_owned()
                        };
                        lines.push(Line::from(Span::styled(format!("on: {on}"), t.muted)));
                    }
                    GridRow::person(who, s(&i["author"]["photo"], "src"), lines)
                })
                .collect();
            let mut st = ListState::default();
            st.select(focused.then_some(sel.min(v.len() - 1)));
            super::draw::grid_list(f, app, inner, grid, &mut st, true);
            return;
        }
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw("  "),
            Span::styled(msg, t.muted),
        ])),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn verbs_read_as_words() {
        assert_eq!(what(&json!({"verb": "Like"})), "liked");
        assert_eq!(
            what(&json!({"verb": "Create", "is_reply": true})),
            "commented on"
        );
        assert_eq!(
            what(&json!({"verb": "Create", "is_reply": false})),
            "posted on your wall"
        );
    }
}
