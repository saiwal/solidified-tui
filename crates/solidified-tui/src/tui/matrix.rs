//! Messenger's Matrix tab (the web's `messenger/matrix/`, beside Direct
//! messages in the header switcher). Rooms and the open room's newest
//! events are hub docs under `crate::matrix::doc_account()` (`mx:rooms`,
//! `mx:room:<id>`, built by `mxworker::assemble`), published by the daemon's
//! Matrix worker while this tab is shown (IPC `mx_watch`, with how many events
//! for history). Messages, replies, edits and reactions go out through the
//! outbox (kind `mx_send`, the relation in the row's title). Images open in a
//! viewer (IPC `mx_media` downloads them into the media cache). Sign-in,
//! recovery, emoji verification and sign-out are CLI commands (`mx …`).
//!
//! In a room, keys go to the input; Esc selects messages (j/k, `r` reply,
//! `e` edit, `+` react, `v` view an image, `k` at the top loads older ones).

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListState, Paragraph};
use serde_json::{Value, json};
use solidified_store::{Action, OutboxKind, OutboxState};

use super::draw::{ChatLine, GridRow, chat_lines, draw_chat_pane, grid_list, queued_line};
use super::nav::Module;
use super::{App, Daemon, Mode, editor, post};
use crate::ipc;
use crate::matrix::doc_account;

/// Events a room shows at first; `k` at the top asks for this many more.
const PAGE: usize = 50;
/// The reaction picker (`+`, then the digit), like the web's quick reactions.
const REACTIONS: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "🎉"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rel {
    Reply,
    Edit,
}

#[derive(Debug, Clone, Default)]
pub struct Mx {
    sel: usize,
    /// The open room's id.
    room: Option<String>,
    input: editor::Editor,
    /// Rows scrolled up from the bottom.
    scroll: usize,
    /// The selected message's event id (keys move it instead of typing).
    pick: Option<String>,
    /// What Enter sends: a reply to / an edit of (kind, event id, label).
    compose: Option<(Rel, String, String)>,
    /// `+` pressed: the next digit reacts.
    reacting: bool,
    /// An image open in the viewer (its media cache key).
    viewing: Option<String>,
    /// Events asked for (grows with history; 0 = `PAGE`).
    limit: usize,
}

impl Mx {
    /// Typing a message (keys go to the input).
    pub fn typing(&self) -> bool {
        self.room.is_some() && self.pick.is_none() && self.viewing.is_none() && !self.reacting
    }

    /// The image viewer or the reaction picker is up (they take any key).
    pub fn modal(&self) -> bool {
        self.viewing.is_some() || self.reacting
    }

    pub fn input_mut(&mut self) -> &mut editor::Editor {
        &mut self.input
    }

    pub fn room(&self) -> Option<&str> {
        self.room.as_deref()
    }

    fn limit(&self) -> usize {
        self.limit.max(PAGE)
    }

    /// The image viewer's or reaction picker's hint (they take raw keys).
    pub fn modal_hint(&self) -> Option<&'static str> {
        if self.viewing.is_some() {
            Some(" Esc close the image")
        } else if self.reacting {
            Some(" 1-6 react (again: take it back)  Esc cancel")
        } else {
            None
        }
    }

    /// The actions the hint line names (keys from the keymap).
    pub fn hint_actions(&self) -> Vec<&'static str> {
        if self.pick.is_some() {
            vec![
                "list.prev",
                "messenger.reply",
                "messenger.edit",
                "messenger.react",
                "messenger.view",
                "messenger.input",
                "back",
            ]
        } else if self.room.is_some() {
            vec!["chat.send", "back", "chat.older", "chat.retry", "chat.drop"]
        } else {
            vec!["list.next", "list.open", "page.tab_prev", "back"]
        }
    }
}

fn doc(app: &App, key: &str) -> Option<Vec<Value>> {
    let (v, _) = app.store.doc(&doc_account(), key).ok().flatten()?;
    serde_json::from_str(&v).ok()
}

/// Unix ms → the hub's UTC timestamp form, for `post::when`.
fn stamp(ms: &Value) -> Option<(String, chrono::NaiveDateTime)> {
    let t = chrono::DateTime::from_timestamp_millis(ms.as_i64()?)?.naive_utc();
    Some((t.format("%Y-%m-%d %H:%M:%S").to_string(), t))
}

/// Media cache key of an event's image.
fn media_key(id: &str) -> String {
    format!("mx:{id}")
}

/// The first line of a message, cut to `n` chars.
fn snippet(text: &str, n: usize) -> String {
    let first = text.lines().next().unwrap_or("");
    let mut s: String = first.chars().take(n).collect();
    if first.chars().count() > n || text.lines().count() > 1 {
        s.push('…');
    }
    s
}

enum Step {
    Stay,
    /// Tell the daemon (the room, or the list).
    Watch(Option<String>),
    /// Back to direct messages.
    Leave,
}

impl App {
    /// Tells the daemon what the tab shows: `Some(room)` (None: the list), or closed.
    pub(super) fn mx_watch(&mut self, w: Option<Option<String>>) {
        if w.is_some() && matches!(self.daemon, Daemon::NotRunning) {
            self.connect_daemon();
        }
        if matches!(self.daemon, Daemon::Running { .. }) {
            let limit = match &self.mode {
                Mode::Matrix(m) => m.limit(),
                _ => PAGE,
            };
            let args = match &w {
                Some(room) => json!({ "room": room, "limit": limit }),
                None => json!({ "off": true }),
            };
            let _ = ipc::call_with(&self.socket, "mx_watch", args);
            if w.is_some() {
                self.mx = ipc::call(&self.socket, "mx_state").unwrap_or_default();
            }
        }
    }

    pub(super) fn open_matrix(&mut self) {
        self.mode = Mode::Matrix(Mx::default());
        self.mx_watch(Some(None));
    }

    fn mx_queue(&mut self, room: &str, body: String, rel: Value) -> Result<()> {
        self.store.enqueue(
            &doc_account(),
            &Action::MxSend {
                room: room.to_owned(),
                body,
                rel: if rel.is_null() {
                    String::new()
                } else {
                    rel.to_string()
                },
            },
        )?;
        self.kick();
        if matches!(self.daemon, Daemon::NotRunning) {
            self.notice = Some("Queued; sent when the daemon runs.".into());
        }
        Ok(())
    }

    /// The image viewer and the reaction picker: any key.
    pub(super) fn matrix_key(&mut self, key: KeyEvent) -> Result<bool> {
        let Mode::Matrix(m) = &mut self.mode else {
            return Ok(true);
        };
        let mut m = std::mem::take(m);
        let r = self.matrix_modal_key(&mut m, key);
        if let Mode::Matrix(slot) = &mut self.mode {
            *slot = m;
        }
        r.map(|()| true)
    }

    fn matrix_modal_key(&mut self, m: &mut Mx, key: KeyEvent) -> Result<()> {
        let Some(room) = m.room.clone() else {
            return Ok(());
        };
        let entries = doc(self, &format!("mx:room:{room}")).unwrap_or_default();
        let at = |id: &Option<String>| {
            id.as_ref()
                .and_then(|id| entries.iter().position(|e| e["id"] == id.as_str()))
        };
        if m.viewing.is_some() {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('v' | 'q')) {
                m.viewing = None;
            }
            return Ok(());
        }
        if m.reacting {
            m.reacting = false;
            if let (KeyCode::Char(c @ '1'..='6'), Some(i)) = (key.code, at(&m.pick)) {
                let emoji = REACTIONS[c as usize - '1' as usize];
                let e = &entries[i];
                let id = e["id"].as_str().unwrap_or("").to_owned();
                let mine = e["reactions"]
                    .as_array()
                    .and_then(|rs| rs.iter().find(|r| r["key"] == emoji))
                    .and_then(|r| r["mine"].as_str().map(str::to_owned));
                match mine {
                    Some(rid) => self.mx_queue(&room, String::new(), json!({ "redact": rid }))?,
                    None => self.mx_queue(&room, emoji.into(), json!({ "react": id }))?,
                }
            }
            return Ok(());
        }
        Ok(())
    }

    pub(super) fn matrix_act(&mut self, a: &str) -> Result<bool> {
        let Mode::Matrix(m) = &mut self.mode else {
            return Ok(false);
        };
        let mut m = std::mem::take(m);
        let r = self.matrix_act_in(&mut m, a);
        if let Mode::Matrix(slot) = &mut self.mode {
            *slot = m;
        }
        match r? {
            None => Ok(false),
            Some(Step::Stay) => Ok(true),
            Some(Step::Watch(w)) => {
                self.mx_watch(Some(w));
                Ok(true)
            }
            Some(Step::Leave) => {
                self.mx_watch(None);
                self.open_module(Module::Direct)?;
                Ok(true)
            }
        }
    }

    /// `None`: not an action of this page.
    fn matrix_act_in(&mut self, m: &mut Mx, a: &str) -> Result<Option<Step>> {
        let Some(room) = m.room.clone() else {
            let rooms = doc(self, "mx:rooms").unwrap_or_default();
            let last = rooms.len().saturating_sub(1);
            match a {
                "back" | "page.tab_prev" => return Ok(Some(Step::Leave)),
                "list.open" => {
                    if let Some(r) = rooms.get(m.sel.min(last)) {
                        if r["invite"] == true {
                            self.notice =
                                Some("Accept invites on the web or in Element for now.".into());
                        } else if let Some(id) = r["id"].as_str() {
                            *m = Mx {
                                sel: m.sel,
                                room: Some(id.to_owned()),
                                ..Default::default()
                            };
                            return Ok(Some(Step::Watch(Some(id.to_owned()))));
                        }
                    }
                }
                _ if super::sel_act(&mut m.sel, last, a) => {}
                _ => return Ok(None),
            }
            return Ok(Some(Step::Stay));
        };
        let entries = doc(self, &format!("mx:room:{room}")).unwrap_or_default();
        let at = |id: &Option<String>| {
            id.as_ref()
                .and_then(|id| entries.iter().position(|e| e["id"] == id.as_str()))
        };
        let id_of = |e: Option<&Value>| e.and_then(|e| e["id"].as_str().map(str::to_owned));

        if m.pick.is_some() {
            // A selected message that vanished (redacted…): the newest instead.
            let i = at(&m.pick).unwrap_or(entries.len().saturating_sub(1));
            let Some(e) = entries.get(i) else {
                m.pick = None;
                return Ok(Some(Step::Stay));
            };
            let id = e["id"].as_str().unwrap_or("").to_owned();
            match a {
                "back" => {
                    m.room = None;
                    m.pick = None;
                    return Ok(Some(Step::Watch(None)));
                }
                "messenger.input" | "list.open" => m.pick = None,
                "list.next" => {
                    m.pick = id_of(entries.get(i + 1)).or(Some(id));
                }
                "list.prev" | "list.page_up" if i == 0 => {
                    // History: ask for more; the selection stays on this message.
                    m.limit = m.limit() + PAGE;
                    m.pick = Some(id);
                    self.notice = Some("Loading older messages…".into());
                    return Ok(Some(Step::Watch(Some(room))));
                }
                "list.prev" => m.pick = id_of(entries.get(i - 1)),
                "list.page_up" => m.pick = id_of(entries.get(i.saturating_sub(10))),
                "list.page_down" => m.pick = id_of(entries.get((i + 10).min(entries.len() - 1))),
                "list.top" => m.pick = id_of(entries.first()),
                "list.bottom" => m.pick = id_of(entries.last()),
                "messenger.reply" => {
                    let label = format!(
                        "{}: {}",
                        e["name"].as_str().unwrap_or(""),
                        snippet(e["text"].as_str().unwrap_or(""), 40)
                    );
                    m.compose = Some((Rel::Reply, id, label));
                    m.pick = None;
                }
                "messenger.edit" => {
                    let me = self.mx["user"].as_str().unwrap_or("");
                    if e["sender"] == me && matches!(e["kind"].as_str(), Some("text" | "emote")) {
                        let text = e["text"].as_str().unwrap_or("");
                        m.input = editor::Editor::new(text);
                        m.compose = Some((Rel::Edit, id, snippet(text, 40)));
                        m.pick = None;
                    } else {
                        self.notice = Some("Only your own text messages can be edited.".into());
                    }
                }
                "messenger.react" => {
                    m.pick = Some(id);
                    m.reacting = true;
                }
                "messenger.view" => {
                    if e["media"].is_null() {
                        self.notice = Some("Not an image.".into());
                    } else if self.picker.is_none() {
                        self.notice = Some(
                            "Images are off ([ui] images) or the terminal can't show them.".into(),
                        );
                    } else {
                        let k = media_key(&id);
                        if !crate::media::path_for(&self.media_dir, &k).exists() {
                            let args = json!({"key": k, "source": e["media"]["source"],
                                              "size": e["media"]["size"]});
                            if let Err(err) = ipc::call_with(&self.socket, "mx_media", args) {
                                self.notice = Some(format!("{err}"));
                            }
                        }
                        m.viewing = Some(k);
                    }
                }
                _ => return Ok(None),
            }
            return Ok(Some(Step::Stay));
        }

        match a {
            "back" if m.compose.is_some() => {
                if matches!(m.compose, Some((Rel::Edit, ..))) {
                    m.input = editor::Editor::new("");
                }
                m.compose = None;
            }
            "back" => {
                if entries.is_empty() {
                    m.room = None;
                    return Ok(Some(Step::Watch(None)));
                }
                m.pick = id_of(entries.last());
            }
            "chat.retry" | "chat.drop" => {
                let c = if a == "chat.retry" { 'r' } else { 'x' };
                let acct = doc_account();
                let failed: Vec<_> = self
                    .store
                    .outbox_open(&acct)?
                    .into_iter()
                    .filter(|q| {
                        q.kind == OutboxKind::MxSend
                            && q.target == room
                            && q.state == OutboxState::Failed
                    })
                    .collect();
                for q in &failed {
                    if c == 'r' {
                        self.store.retry(q.id)?;
                    } else {
                        self.store.discard(&acct, q.id)?;
                    }
                }
                // Dropped text (messages, replies, edits) comes back into the input.
                if c == 'x' {
                    let mut text: Vec<String> = failed
                        .iter()
                        .filter(|q| {
                            !q.title.contains("\"react\"") && !q.title.contains("\"redact\"")
                        })
                        .map(|q| q.body.clone())
                        .collect();
                    if !text.is_empty() {
                        if !m.input.is_blank() {
                            text.push(m.input.text());
                        }
                        m.input = editor::Editor::new(&text.join("\n"));
                    }
                }
                if c == 'r' {
                    self.kick();
                }
            }
            "chat.older" => m.scroll += 10,
            "chat.newer" => m.scroll = m.scroll.saturating_sub(10),
            "chat.send" => {
                if !m.input.is_blank() {
                    let rel = match m.compose.take() {
                        Some((Rel::Reply, id, _)) => json!({ "reply": id }),
                        Some((Rel::Edit, id, _)) => json!({ "edit": id }),
                        None => Value::Null,
                    };
                    let body = m.input.text();
                    m.input = editor::Editor::new("");
                    m.scroll = 0;
                    self.mx_queue(&room, body, rel)?;
                }
            }
            _ => return Ok(None),
        }
        Ok(Some(Step::Stay))
    }
}

/// Header switcher like the web's Messenger tabs; then rooms beside the open room.
pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme.clone();
    let Mode::Matrix(m) = &app.mode else {
        return;
    };
    let m = m.clone();
    let focused = app.focus == super::Focus::Main;
    let b = super::draw::block(app, "Messenger", focused).style(t.base);
    let mut inner = b.inner(area);
    f.render_widget(b, area);
    let segs = ["Direct messages".to_owned(), "Matrix".to_owned()];
    let note = app.mx["error"].as_str().unwrap_or("").to_owned();
    inner = super::draw::switcher(f, app, inner, &segs, 1, &note);

    let msg = if matches!(app.daemon, Daemon::NotRunning) {
        Some("Matrix runs in the daemon: start `solidified-tui daemon`.")
    } else if app.mx["signed_in"] == false {
        Some("Not signed in. Run `solidified-tui mx login @you:server` in a shell.")
    } else {
        None
    };
    let rooms = doc(app, "mx:rooms");
    if let Some(msg) = msg.or(rooms.is_none().then_some("Loading…")) {
        f.render_widget(
            Line::from(vec![Span::raw("  "), Span::styled(msg, t.muted)]),
            inner,
        );
        return;
    }
    let rooms = rooms.unwrap_or_default();
    let [left, sep, right] = Layout::horizontal([
        Constraint::Percentage(34),
        Constraint::Length(3),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let rule: Vec<Line> = (0..sep.height)
        .map(|_| Line::from(Span::styled(" │ ", t.rule)))
        .collect();
    f.render_widget(Paragraph::new(rule), sep);

    let now = chrono::Utc::now().naive_utc();
    if rooms.is_empty() {
        f.render_widget(
            Line::from(vec![Span::raw("  "), Span::styled("No rooms.", t.muted)]),
            left,
        );
    } else {
        let grid: Vec<GridRow> = rooms
            .iter()
            .map(|r| {
                let name = r["name"].as_str().unwrap_or("").to_owned();
                let unread = r["unread"].as_u64().unwrap_or(0);
                let style = if unread > 0 || r["invite"] == true {
                    t.base.add_modifier(Modifier::BOLD)
                } else {
                    t.base
                };
                let mut head = vec![Span::styled(name, style)];
                if unread > 0 {
                    let mention = r["highlight"].as_u64().unwrap_or(0) > 0;
                    head.push(Span::styled(
                        format!(
                            "  {unread} new{}",
                            if mention { ", mentions you" } else { "" }
                        ),
                        t.accent,
                    ));
                }
                let mut meta: Vec<String> = Vec::new();
                if r["invite"] == true {
                    meta.push("invite".into());
                }
                meta.push(if r["dm"] == true { "direct" } else { "room" }.into());
                if r["encrypted"] == true {
                    meta.push("encrypted".into());
                }
                if let Some((ts, _)) = stamp(&r["ts"]) {
                    meta.push(post::when(&ts, now));
                }
                GridRow::new(vec![
                    Line::from(head),
                    Line::from(Span::styled(meta.join(" · "), t.muted)),
                ])
            })
            .collect();
        let mut st = ListState::default();
        st.select(Some(m.sel.min(rooms.len() - 1)));
        grid_list(f, app, left, grid, &mut st, false);
    }

    let Some(room) = m.room.clone() else {
        f.render_widget(
            Line::from(vec![
                Span::raw("  "),
                Span::styled("Enter opens a room.", t.muted),
            ]),
            right,
        );
        return;
    };
    if let Some(k) = &m.viewing {
        draw_viewer(f, app, right, k);
        return;
    }
    let me = app.mx["user"].as_str().unwrap_or("").to_owned();
    let entries = doc(app, &format!("mx:room:{room}")).unwrap_or_default();
    let mut lines: Vec<ChatLine> = Vec::new();
    for e in &entries {
        let name = e["name"].as_str().unwrap_or("").to_owned();
        let sender = e["sender"].as_str().unwrap_or("").to_owned();
        let stamped = stamp(&e["ts"]);
        let who = if sender == me { t.accent } else { t.base };
        let mut head = vec![Span::styled(name.clone(), who.add_modifier(Modifier::BOLD))];
        if let Some((ts, _)) = &stamped {
            head.push(Span::styled(" · ", t.rule));
            head.push(Span::styled(post::when(ts, now), t.muted));
        }
        if e["edited"] == true {
            head.push(Span::styled(" · edited", t.muted));
        }
        let style = match e["kind"].as_str() {
            Some("text" | "emote") => t.base,
            // Notices, files, state, calls, undecryptable: quieter.
            _ => t.muted.add_modifier(Modifier::ITALIC),
        };
        let mut pre = Vec::new();
        if let Some(to) = e["reply_to"].as_str() {
            let quoted = match entries.iter().find(|x| x["id"] == to) {
                Some(x) => format!(
                    "↳ {}: {}",
                    x["name"].as_str().unwrap_or(""),
                    snippet(x["text"].as_str().unwrap_or(""), 50)
                ),
                None => "↳ in reply to an older message".into(),
            };
            pre.push(Line::from(Span::styled(quoted, t.muted)));
        }
        let selected = m.pick.is_some() && m.pick.as_deref() == e["id"].as_str();
        let mut post_lines = Vec::new();
        if !e["media"].is_null() && selected {
            post_lines.push(Line::from(Span::styled("v views the image", t.muted)));
        }
        let reactions: Vec<Span<'static>> = e["reactions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|r| {
                let text = format!("{} {}", r["key"].as_str().unwrap_or(""), r["count"]);
                // Ours in words too, for NO_COLOR.
                let (text, style) = if r["mine"].is_string() {
                    (
                        format!("{text} (you)"),
                        t.accent.add_modifier(Modifier::BOLD),
                    )
                } else {
                    (text, t.muted)
                };
                [Span::styled(text, style), Span::raw("  ")]
            })
            .collect();
        if !reactions.is_empty() {
            post_lines.push(Line::from(reactions));
        }
        lines.push(ChatLine {
            who: name,
            key: sender,
            head,
            at: stamped.map(|s| s.1),
            text: e["text"].as_str().unwrap_or("").to_owned(),
            style,
            pre,
            post: post_lines,
            selected,
        });
    }
    let queued = app.store.outbox_open(&doc_account()).unwrap_or_default();
    lines.extend(
        queued
            .iter()
            .filter(|q| q.kind == OutboxKind::MxSend && q.target == room)
            .map(|q| {
                let mut l = queued_line(&t, q, "Ctrl+R retry, Ctrl+X drop");
                let rel: Value = serde_json::from_str(&q.title).unwrap_or_default();
                if rel["react"].is_string() {
                    l.text = format!("reacting {}", q.body);
                } else if rel["redact"].is_string() {
                    l.text = "taking back a reaction".into();
                } else if rel["edit"].is_string() {
                    l.text = format!("edit: {}", q.body);
                }
                l
            }),
    );
    let (mut rows, sel) = chat_lines(app, right, &lines);
    // What the input is for, or the reaction picker, under the log.
    if m.reacting {
        let mut spans = vec![Span::raw("  "), Span::styled("React: ", t.muted)];
        for (i, r) in REACTIONS.iter().enumerate() {
            spans.push(Span::styled(format!("{} {r}  ", i + 1), t.base));
        }
        rows.push(Line::from(spans));
    } else if let Some((rel, _, label)) = &m.compose {
        let what = if *rel == Rel::Reply {
            "Replying to"
        } else {
            "Editing"
        };
        rows.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{what} {label}  (Esc cancels)"), t.accent),
        ]));
    }
    // Keep the selected message in view.
    let h = right.height.saturating_sub(4) as usize;
    let mut scroll = m.scroll;
    if let Some((start, end)) = sel {
        let max = rows.len().saturating_sub(end);
        let min = rows.len().saturating_sub(start).saturating_sub(h);
        scroll = scroll.clamp(min.min(max), max);
    }
    if let Mode::Matrix(mm) = &mut app.mode {
        mm.scroll = scroll;
        draw_chat_pane(
            f,
            &t,
            right,
            rows,
            scroll,
            "  No messages yet. Type below.",
            &mut mm.input,
        );
    }
}

/// An image filling the room pane; "Downloading…" until the daemon has it.
fn draw_viewer(f: &mut Frame, app: &mut App, area: Rect, key: &str) {
    let t = app.theme.clone();
    let [top, _, img] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    f.render_widget(
        Line::from(vec![
            Span::raw("  "),
            Span::styled("Image · Esc closes", t.muted),
        ]),
        top,
    );
    if crate::media::path_for(&app.media_dir, key).exists() {
        super::draw::draw_thumb(f, app, key, img);
    } else {
        f.render_widget(
            Line::from(vec![Span::raw("  "), Span::styled("Downloading…", t.muted)]),
            img,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_utc_hub_form() {
        let (s, _) = stamp(&json!(1_700_000_000_000_i64)).unwrap();
        assert_eq!(s, "2023-11-14 22:13:20");
        assert!(stamp(&Value::Null).is_none());
    }

    #[test]
    fn snippets_cut_at_the_first_line() {
        assert_eq!(snippet("short", 40), "short");
        assert_eq!(snippet("two\nlines", 40), "two…");
        assert_eq!(snippet("abcdef", 3), "abc…");
    }
}
