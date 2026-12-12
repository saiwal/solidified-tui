//! The bookmarks page (the web's `bookmarks` module): the channel's bookmark
//! folders and their links (`GET /spa/bookmarks`, hub doc `bookmarks`), your
//! own folders first, then those saved from connections' posts. Enter opens a
//! link in the browser (`visit_url`, which carries magic auth for zot hubs);
//! adds, edits, renames and deletes go through the outbox.

use anyhow::Result;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph, Wrap};
use serde_json::{Value, json};
use solidified_store::{Action, OutboxKind};

use super::windows::{MenuAct, Popup};
use super::{App, Mode, editor};

/// What the line at the bottom is asking for.
#[derive(Debug, Clone)]
pub enum Step {
    /// A new bookmark's address, then its title; into folder `menu` (0: the
    /// hub's default folder).
    NewUrl {
        menu: i64,
    },
    NewTitle {
        menu: i64,
        url: String,
    },
    /// A bookmark's title, then its address.
    Title {
        id: i64,
    },
    Url {
        id: i64,
        title: String,
    },
    /// A folder's new name.
    Folder {
        id: i64,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Bm {
    pub sel: usize,
    pub input: Option<(Step, editor::Editor)>,
}

/// One list row: a folder heading, or a bookmark in the folder before it.
#[derive(Debug, Clone)]
pub enum Row {
    Folder {
        id: i64,
        label: String,
        system: bool,
        count: usize,
        note: &'static str,
    },
    Item {
        /// 0 for one still queued.
        id: i64,
        menu: i64,
        v: Value,
        note: &'static str,
    },
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

/// The folders and their bookmarks as rows, own folders first (the web's two
/// sections), with queued writes applied. `None`: not fetched yet.
pub fn rows(app: &App) -> Option<Vec<Row>> {
    let a = app.acct()?;
    let (doc, _) = app.store.doc(a, "w:bookmarks").ok().flatten()?;
    let doc: Value = serde_json::from_str(&doc).unwrap_or_default();
    let open = app.store.outbox_open(a).unwrap_or_default();
    Some(layout(&doc, &open))
}

fn layout(doc: &Value, open: &[solidified_store::OutboxRow]) -> Vec<Row> {
    let mut menus: Vec<&Value> = doc["menus"].as_array().into_iter().flatten().collect();
    // Stable: the hub's name order within each section.
    menus.sort_by_key(|m| m["system"].as_bool() == Some(true));
    let pending = |target: &str| {
        open.iter()
            .filter(move |r| r.target == target)
            .collect::<Vec<_>>()
    };
    let mut out = Vec::new();
    for m in menus {
        let id = m["id"].as_i64().unwrap_or(0);
        let mut label = match s(m, "label") {
            "" => s(m, "name").to_owned(),
            l => l.to_owned(),
        };
        let mut note = "";
        for r in pending(&format!("folder/{id}")) {
            match r.kind {
                OutboxKind::BookmarkEdit => {
                    let b: Value = serde_json::from_str(&r.body).unwrap_or_default();
                    label = s(&b, "name").to_owned();
                    note = "renaming";
                }
                OutboxKind::BookmarkDelete => note = "deleting",
                _ => {}
            }
        }
        let mut items: Vec<Row> = m["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                let iid = v["id"].as_i64().unwrap_or(0);
                let mut v = v.clone();
                let mut n = note;
                for r in pending(&iid.to_string()) {
                    match r.kind {
                        OutboxKind::BookmarkEdit => {
                            let b: Value = serde_json::from_str(&r.body).unwrap_or_default();
                            for k in ["title", "url"] {
                                if let Some(x) = b.get(k) {
                                    v[k] = x.clone();
                                    if k == "url" {
                                        v["visit_url"] = x.clone();
                                    }
                                }
                            }
                            if n.is_empty() {
                                n = "changing";
                            }
                        }
                        OutboxKind::BookmarkDelete => n = "deleting",
                        _ => {}
                    }
                }
                Row::Item {
                    id: iid,
                    menu: id,
                    v,
                    note: n,
                }
            })
            .collect();
        items.extend(queued_adds(open, id));
        out.push(Row::Folder {
            id,
            label,
            system: m["system"].as_bool() == Some(true),
            count: items.len(),
            note,
        });
        out.extend(items);
    }
    // Adds into the default folder (or one not listed yet) go last, headless.
    let known: Vec<i64> = out
        .iter()
        .filter_map(|r| match r {
            Row::Folder { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    out.extend(
        open.iter()
            .filter(|r| r.kind == OutboxKind::BookmarkAdd)
            .filter_map(|r| serde_json::from_str::<Value>(&r.body).ok())
            .filter(|b| !known.contains(&b["menu_id"].as_i64().unwrap_or(0)))
            .map(|v| Row::Item {
                id: 0,
                menu: 0,
                v,
                note: "adding",
            }),
    );
    out
}

fn queued_adds(open: &[solidified_store::OutboxRow], menu: i64) -> Vec<Row> {
    open.iter()
        .filter(|r| r.kind == OutboxKind::BookmarkAdd)
        .filter_map(|r| serde_json::from_str::<Value>(&r.body).ok())
        .filter(|b| b["menu_id"].as_i64() == Some(menu))
        .map(|v| Row::Item {
            id: 0,
            menu,
            v,
            note: "adding",
        })
        .collect()
}

impl App {
    /// Keys of the bookmarks page.
    pub(super) fn bookmarks_act(&mut self, a: &str) -> Result<bool> {
        let Mode::Bookmarks(b) = &self.mode else {
            return Ok(false);
        };
        let mut b = b.clone();
        let list = rows(self).unwrap_or_default();
        let last = list.len().saturating_sub(1);
        let cur = list.get(b.sel.min(last)).cloned();
        if let Some((step, ed)) = &mut b.input {
            match a {
                "back" => b.input = None,
                "line.submit" => {
                    let text = ed.text().trim().to_owned();
                    let next = match step.clone() {
                        Step::NewUrl { menu } if !text.is_empty() => Some(Step::NewTitle {
                            menu,
                            url: text.clone(),
                        }),
                        Step::NewTitle { menu, url } => {
                            // Core requires a title; the web falls back to the address.
                            let title = if text.is_empty() { url.clone() } else { text };
                            let mut add = json!({"url": url, "title": title});
                            if menu != 0 {
                                add["menu_id"] = menu.into();
                            }
                            self.enqueue(Action::BookmarkAdd {
                                bookmark: add.to_string(),
                            })?;
                            None
                        }
                        Step::Title { id } if !text.is_empty() => {
                            Some(Step::Url { id, title: text })
                        }
                        Step::Url { id, title } if !text.is_empty() => {
                            self.enqueue(Action::BookmarkEdit {
                                target: id.to_string(),
                                body: json!({"title": title, "url": text}).to_string(),
                            })?;
                            None
                        }
                        Step::Folder { id } if !text.is_empty() => {
                            self.enqueue(Action::BookmarkEdit {
                                target: format!("folder/{id}"),
                                body: json!({ "name": text }).to_string(),
                            })?;
                            None
                        }
                        // An empty address, title or name: keep asking.
                        s => Some(s),
                    };
                    b.input = next.map(|st| {
                        let pre = match (&st, &cur) {
                            (Step::Url { .. }, Some(Row::Item { v, .. })) => s(v, "url"),
                            _ => "",
                        };
                        (st, editor::Editor::single_line(pre))
                    });
                }
                _ => return Ok(false),
            }
        } else {
            match a {
                "back" => {
                    self.mode = Mode::Feed;
                    return Ok(true);
                }
                "list.open" => {
                    if let Some(Row::Item { v, .. }) = &cur {
                        let url = match s(v, "visit_url") {
                            "" => s(v, "url"),
                            u => u,
                        };
                        self.notice = Some(match super::open_url(url) {
                            Ok(()) => format!("Opened {}", s(v, "url")),
                            Err(e) => format!("Couldn't open {url}: {e}"),
                        });
                    }
                }
                "page.primary" => {
                    // Into the selected own folder; else the hub's default one.
                    let menu = match &cur {
                        Some(Row::Folder {
                            id, system: false, ..
                        }) => *id,
                        Some(Row::Item { menu, .. })
                            if list.iter().any(
                                |r| matches!(r, Row::Folder { id, system: false, .. } if id == menu),
                            ) =>
                        {
                            *menu
                        }
                        _ => 0,
                    };
                    b.input = Some((Step::NewUrl { menu }, editor::Editor::single_line("")));
                }
                "item.edit" => match &cur {
                    Some(Row::Item { id, v, note, .. }) if *id != 0 && *note != "deleting" => {
                        b.input = Some((
                            Step::Title { id: *id },
                            editor::Editor::single_line(s(v, "title")),
                        ));
                    }
                    Some(Row::Folder {
                        id, label, note, ..
                    }) if *note != "deleting" => {
                        b.input =
                            Some((Step::Folder { id: *id }, editor::Editor::single_line(label)));
                    }
                    _ => {}
                },
                "item.delete" => match &cur {
                    Some(Row::Item { id, v, note, .. }) if *id != 0 && *note != "deleting" => {
                        self.popup = Some(confirm(
                            format!("Delete the bookmark \u{201c}{}\u{201d}?", s(v, "title")),
                            "Delete it",
                            id.to_string(),
                        ));
                    }
                    Some(Row::Folder {
                        id,
                        label,
                        count,
                        note,
                        ..
                    }) if *note != "deleting" => {
                        self.popup = Some(confirm(
                            format!("Delete the folder \u{201c}{label}\u{201d}?"),
                            &format!(
                                "Delete it and its {count} bookmark{}",
                                if *count == 1 { "" } else { "s" }
                            ),
                            format!("folder/{id}"),
                        ));
                    }
                    _ => {}
                },
                _ if super::sel_act(&mut b.sel, last, a) => {}
                _ => return Ok(false),
            }
        }
        if let Mode::Bookmarks(m) = &mut self.mode {
            *m = b;
        }
        Ok(true)
    }
}

fn confirm(title: String, yes: &str, target: String) -> Popup {
    let mut list = ListState::default();
    list.select(Some(0));
    Popup::Menu {
        title,
        items: vec![
            ('n', "Keep it".into(), MenuAct::Nothing),
            ('y', yes.into(), MenuAct::ConfirmDeleteBookmark(target)),
        ],
        list,
    }
}

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Bookmarks(b) = &app.mode else {
        return;
    };
    let b = b.clone();
    let focused = app.focus == super::Focus::Main;
    let blk = super::draw::block(app, "Bookmarks", focused).style(t.base);
    let mut inner = blk.inner(area);
    f.render_widget(blk, area);

    if let Some((step, ed)) = &b.input {
        let [rest, sep, line] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        inner = rest;
        let label = match step {
            Step::NewUrl { .. } => "New bookmark, address: ",
            Step::NewTitle { .. } => "Title (empty: the address): ",
            Step::Title { .. } => "Title: ",
            Step::Url { .. } => "Address: ",
            Step::Folder { .. } => "Folder name: ",
        };
        let lw = label.chars().count() as u16;
        let mut ed = ed.clone();
        let w = line.width.saturating_sub(lw + 2) as usize;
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
        f.set_cursor_position((line.x + 2 + lw + cur.1 as u16, line.y));
    }

    let msg = match rows(app) {
        None => Some(
            "Not fetched yet (the daemon fetches it while this page shows; \
             the channel needs the Bookmarks app)."
                .to_owned(),
        ),
        Some(l) if l.is_empty() => Some(
            "No bookmarks yet. n adds one; links saved from posts on the web land here too."
                .to_owned(),
        ),
        Some(_) => None,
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
    let list = rows(app).unwrap_or_default();
    let note = |n: &'static str| Span::styled(n, t.warning.add_modifier(Modifier::ITALIC));
    let grid: Vec<super::draw::GridRow> = list
        .iter()
        .map(|r| match r {
            Row::Folder {
                label,
                system,
                count,
                note: n,
                ..
            } => {
                let mut meta = vec![Span::styled(
                    format!("{count} bookmark{}", if *count == 1 { "" } else { "s" }),
                    t.muted,
                )];
                if *system {
                    meta.push(Span::styled(" · ", t.rule));
                    meta.push(Span::styled("from a connection's post", t.muted));
                }
                if !n.is_empty() {
                    meta.push(Span::raw("  "));
                    meta.push(note(n));
                }
                super::draw::GridRow::new(vec![
                    Line::from(Span::styled(
                        format!("▸ {label}"),
                        t.body.heading.add_modifier(Modifier::BOLD),
                    )),
                    Line::from(meta),
                ])
            }
            Row::Item { v, note: n, .. } => {
                let mut head = vec![Span::raw("  ")];
                for (flag, badge) in [("is_chat", "chat"), ("private", t.body.icons.lock)] {
                    if v[flag].as_bool() == Some(true) {
                        head.push(Span::styled(badge, t.accent));
                        head.push(Span::raw(" "));
                    }
                }
                head.push(Span::styled(
                    s(v, "title").to_owned(),
                    t.base.add_modifier(Modifier::BOLD),
                ));
                let mut meta = vec![
                    Span::raw("  "),
                    Span::styled(s(v, "url").to_owned(), t.muted),
                ];
                if !n.is_empty() {
                    meta.push(Span::raw("  "));
                    meta.push(note(n));
                }
                super::draw::GridRow::new(vec![Line::from(head), Line::from(meta)])
            }
        })
        .collect();
    let mut st = ListState::default();
    st.select(focused.then_some(b.sel.min(list.len() - 1)));
    super::draw::grid_list(f, app, inner, grid, &mut st, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_folders_first_with_queued_writes() {
        let doc = json!({"menus": [
            {"id": 1, "name": "abc Ann", "label": "Ann's bookmarks", "system": true,
             "items": [{"id": 10, "title": "A", "url": "https://a"}]},
            {"id": 2, "name": "Mine", "label": "Mine", "system": false,
             "items": [{"id": 20, "title": "B", "url": "https://b"}]}
        ]});
        let mut st = solidified_store::Store::open_in_memory().unwrap();
        let a = solidified_store::Account {
            hub: "h".into(),
            channel: "c".into(),
        };
        st.add_account(&a, "C").unwrap();
        for act in [
            Action::BookmarkEdit {
                target: "20".into(),
                body: r#"{"title":"B2","url":"https://b2"}"#.into(),
            },
            Action::BookmarkDelete {
                target: "folder/1".into(),
            },
            Action::BookmarkAdd {
                bookmark: r#"{"url":"https://c","title":"C","menu_id":2}"#.into(),
            },
            Action::BookmarkAdd {
                bookmark: r#"{"url":"https://d","title":"D"}"#.into(),
            },
        ] {
            st.enqueue(&a, &act).unwrap();
        }
        let open = st.outbox_open(&a).unwrap();
        let got: Vec<String> = layout(&doc, &open)
            .iter()
            .map(|r| match r {
                Row::Folder {
                    label, count, note, ..
                } => format!("{label}:{count}:{note}"),
                Row::Item { v, note, .. } => format!("{}:{}:{note}", s(v, "title"), s(v, "url")),
            })
            .collect();
        assert_eq!(
            got,
            [
                "Mine:2:",
                "B2:https://b2:changing",
                "C:https://c:adding",
                "Ann's bookmarks:1:deleting",
                "A:https://a:deleting",
                "D:https://d:adding",
            ]
        );
    }
}
