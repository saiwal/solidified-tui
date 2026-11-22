//! Terminal UI. Reads SQLite and writes the outbox; never touches the network
//! (handoff §2.4). The daemon does the sending and tells us when data changed.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use serde_json::Value;
use solidified_render::plain_text;
use solidified_store::{
    Account, Action, ItemRow, NotificationRow, OutboxKind, OutboxRow, OutboxState, Store,
};

use crate::{ago, ipc};

/// ponytail: the feed loads one fixed window; paging on scroll comes with the real Feed view.
const FEED_WINDOW: u32 = 500;
/// The hub only ever returns its newest 50, so a few more covers history.
const NOTIFICATIONS_SHOWN: u32 = 100;

/// Keeps a selection valid after the list changed length.
fn clamp(list: &mut ListState, len: usize) {
    let sel = list.selected().unwrap_or(0);
    list.select((len > 0).then(|| sel.min(len - 1)));
}

enum Msg {
    Input(Event),
    Daemon(Value),
    DaemonGone,
}

#[derive(Default)]
enum Daemon {
    #[default]
    NotRunning,
    Running {
        online: Option<bool>,
        last_sync: Option<i64>,
        error: Option<String>,
    },
}

enum Mode {
    Feed,
    /// `target`: parent uuid and author name for a reply; `None` for a new post.
    Compose {
        target: Option<(String, String)>,
        text: String,
    },
    Outbox {
        rows: Vec<OutboxRow>,
        list: ListState,
    },
    Notifications {
        rows: Vec<NotificationRow>,
        list: ListState,
    },
}

struct App {
    store: Store,
    accounts: Vec<Account>,
    current: usize,
    rows: Vec<ItemRow>,
    list: ListState,
    queued: usize,
    failed: usize,
    unread: u32,
    mode: Mode,
    daemon: Daemon,
    notice: Option<String>,
    socket: PathBuf,
    tx: Sender<Msg>,
}

impl App {
    fn acct(&self) -> Option<&Account> {
        self.accounts.get(self.current)
    }

    fn reload(&mut self) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        self.rows = self.store.stream(&a, "network", FEED_WINDOW, 0)?;
        let open = self.store.outbox_open(&a)?;
        self.failed = open
            .iter()
            .filter(|r| r.state == OutboxState::Failed)
            .count();
        self.queued = open.len() - self.failed;
        let sel = self.list.selected().unwrap_or(0);
        self.list
            .select((!self.rows.is_empty()).then(|| sel.min(self.rows.len() - 1)));
        self.unread = self.store.unseen_count(&a)?;
        match &mut self.mode {
            Mode::Outbox { rows, list } => {
                *rows = open;
                clamp(list, rows.len());
            }
            Mode::Notifications { rows, list } => {
                *rows = self.store.notifications(&a, NOTIFICATIONS_SHOWN)?;
                clamp(list, rows.len());
            }
            _ => {}
        }
        Ok(())
    }

    fn selected(&self) -> Option<&ItemRow> {
        self.list.selected().and_then(|i| self.rows.get(i))
    }

    fn connect_daemon(&mut self) -> bool {
        let tx = self.tx.clone();
        let ok = ipc::subscribe(&self.socket, move |ev| {
            let _ = tx.send(match ev {
                Some(v) => Msg::Daemon(v),
                None => Msg::DaemonGone,
            });
        })
        .is_ok();
        if ok {
            self.daemon = Daemon::Running {
                online: None,
                last_sync: None,
                error: None,
            };
        }
        ok
    }

    /// Asks the daemon to send the outbox now; without a daemon it waits for one.
    fn kick(&self) {
        if matches!(self.daemon, Daemon::Running { .. }) {
            let _ = ipc::call(&self.socket, "flush");
        }
    }

    fn enqueue(&mut self, action: Action) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        self.store.enqueue(&a, &action)?;
        self.reload()?;
        self.kick();
        if matches!(self.daemon, Daemon::NotRunning) {
            self.notice = Some("Queued. No daemon: it is sent at the next `utsukta sync`.".into());
        }
        Ok(())
    }
}

pub fn run(store: Store, accounts: Vec<Account>, socket: PathBuf) -> Result<()> {
    let (tx, rx) = channel();
    let mut app = App {
        store,
        accounts,
        current: 0,
        rows: Vec::new(),
        list: ListState::default(),
        queued: 0,
        failed: 0,
        unread: 0,
        mode: Mode::Feed,
        daemon: Daemon::NotRunning,
        notice: None,
        socket,
        tx: tx.clone(),
    };
    app.reload()?;
    app.connect_daemon();

    // Input on its own thread so one blocking `recv` waits for keys and daemon
    // events alike: no polling, no tick, ~0% CPU when idle.
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if tx.send(Msg::Input(ev)).is_err() {
                break;
            }
        }
    });

    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app, &rx);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App, rx: &Receiver<Msg>) -> Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;
        match rx.recv()? {
            Msg::Input(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                if !on_key(app, key)? {
                    return Ok(());
                }
            }
            Msg::Input(_) => {} // resize etc.: redraw
            Msg::Daemon(v) => match v["event"].as_str() {
                Some("changed") => app.reload()?,
                Some("status") => {
                    let d = &v["data"];
                    app.daemon = Daemon::Running {
                        online: d["online"].as_bool(),
                        last_sync: d["last_sync"].as_i64(),
                        error: d["error"].as_str().map(str::to_owned),
                    };
                    app.reload()?; // outbox counts change as rows are sent
                }
                _ => {}
            },
            Msg::DaemonGone => app.daemon = Daemon::NotRunning,
        }
    }
}

/// Returns false to quit.
fn on_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        return Ok(false);
    }
    match &mut app.mode {
        Mode::Compose { target, text } => match key.code {
            KeyCode::Char('s') if ctrl => {
                if text.trim().is_empty() {
                    app.notice = Some("Nothing to send.".into());
                    return Ok(true);
                }
                let body = std::mem::take(text);
                let (action, draft) = match target.take() {
                    Some((parent, _)) => (
                        Action::Comment {
                            parent: parent.clone(),
                            body,
                        },
                        parent,
                    ),
                    None => (
                        Action::Post {
                            title: String::new(),
                            body,
                        },
                        String::new(),
                    ),
                };
                app.mode = Mode::Feed;
                if let Some(a) = app.acct().cloned() {
                    app.store.save_draft(&a, &draft, "")?;
                }
                app.notice = None;
                app.enqueue(action)?;
            }
            KeyCode::Esc => {
                let draft = target.as_ref().map(|t| t.0.clone()).unwrap_or_default();
                let body = std::mem::take(text);
                app.mode = Mode::Feed;
                if let Some(a) = app.acct().cloned() {
                    app.store.save_draft(&a, &draft, &body)?;
                    if !body.trim().is_empty() {
                        app.notice = Some("Draft saved.".into());
                    }
                }
            }
            KeyCode::Enter => text.push('\n'),
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c) if !ctrl => text.push(c),
            _ => {}
        },
        Mode::Outbox { rows, list } => {
            let sel = list.selected().and_then(|i| rows.get(i)).cloned();
            match key.code {
                KeyCode::Esc | KeyCode::Char('o') | KeyCode::Char('q') => app.mode = Mode::Feed,
                KeyCode::Char('j') | KeyCode::Down => list.select_next(),
                KeyCode::Char('k') | KeyCode::Up => list.select_previous(),
                KeyCode::Enter | KeyCode::Char('r') => {
                    if let Some(r) = sel.filter(|r| r.state == OutboxState::Failed) {
                        app.store.retry(r.id)?;
                        app.reload()?;
                        app.kick();
                    }
                }
                KeyCode::Char('d') => {
                    if let (Some(r), Some(a)) = (sel, app.acct().cloned()) {
                        app.notice = Some(if !app.store.discard(&a, r.id)? {
                            "Can't discard: it may already be on the hub.".into()
                        } else if r.kind == OutboxKind::React {
                            "Discarded.".into()
                        } else {
                            "Discarded; the text is kept in your drafts.".into()
                        });
                        app.reload()?;
                    }
                }
                _ => {}
            }
        }
        Mode::Notifications { rows, list } => {
            let sel = list.selected().and_then(|i| rows.get(i)).cloned();
            match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => app.mode = Mode::Feed,
                KeyCode::Char('j') | KeyCode::Down => list.select_next(),
                KeyCode::Char('k') | KeyCode::Up => list.select_previous(),
                KeyCode::Char('a') => {
                    app.enqueue(Action::NotifyAllSeen)?;
                    app.notice = Some("All marked read.".into());
                }
                KeyCode::Enter => {
                    let Some(n) = sel else { return Ok(true) };
                    if !n.seen {
                        app.enqueue(Action::NotifySeen {
                            notify_id: n.notify_id,
                        })?;
                    }
                    // Jump to the post when it's in the cached feed.
                    if let Some(i) = app.rows.iter().position(|r| r.uuid == n.b64mid) {
                        app.list.select(Some(i));
                        app.mode = Mode::Feed;
                    } else if !n.link.is_empty() {
                        app.notice = Some(format!("Not in the cached feed: {}", n.link));
                    }
                }
                _ => {}
            }
        }
        Mode::Feed => {
            app.notice = None;
            let move_by = |app: &mut App, d: isize| {
                if !app.rows.is_empty() {
                    let max = app.rows.len() as isize - 1;
                    let cur = app.list.selected().unwrap_or(0) as isize;
                    app.list
                        .select(Some((cur.saturating_add(d)).clamp(0, max) as usize));
                }
            };
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(false),
                KeyCode::Char('j') | KeyCode::Down => move_by(app, 1),
                KeyCode::Char('k') | KeyCode::Up => move_by(app, -1),
                KeyCode::PageDown => move_by(app, 10),
                KeyCode::PageUp => move_by(app, -10),
                KeyCode::Char('g') | KeyCode::Home => move_by(app, isize::MIN),
                KeyCode::Char('G') | KeyCode::End => move_by(app, isize::MAX),
                KeyCode::Char('R') => app.reload()?,
                KeyCode::Tab if app.accounts.len() > 1 => {
                    app.current = (app.current + 1) % app.accounts.len();
                    app.list.select(Some(0));
                    app.reload()?;
                }
                KeyCode::Char('c') if app.acct().is_some() => {
                    let a = app.acct().cloned().unwrap_or_else(|| unreachable!());
                    app.mode = Mode::Compose {
                        target: None,
                        text: app.store.draft(&a, "")?.unwrap_or_default(),
                    };
                }
                KeyCode::Char('r') => {
                    if let (Some(it), Some(a)) = (app.selected().cloned(), app.acct().cloned()) {
                        app.mode = Mode::Compose {
                            text: app.store.draft(&a, &it.uuid)?.unwrap_or_default(),
                            target: Some((it.uuid, it.author_name)),
                        };
                    }
                }
                KeyCode::Char('l') => {
                    if let Some(it) = app.selected().cloned() {
                        if it.uuid.starts_with("local:") {
                            app.notice =
                                Some("Not posted yet; like it once it's on the hub.".into());
                        } else {
                            app.enqueue(Action::React {
                                target: it.uuid,
                                like: !it.viewer_liked,
                            })?;
                        }
                    }
                }
                KeyCode::Char('s') => {
                    if matches!(app.daemon, Daemon::NotRunning) {
                        app.connect_daemon();
                    }
                    app.notice = Some(match app.daemon {
                        Daemon::Running { .. } => match ipc::call(&app.socket, "sync_now") {
                            Ok(_) => "Syncing…".into(),
                            Err(e) => format!("{e}"),
                        },
                        Daemon::NotRunning => {
                            "No daemon: start `utsukta daemon`, or run `utsukta sync`.".into()
                        }
                    });
                }
                KeyCode::Char('o') => {
                    if let Some(a) = app.acct().cloned() {
                        let rows = app.store.outbox_open(&a)?;
                        let mut list = ListState::default();
                        list.select((!rows.is_empty()).then_some(0));
                        app.mode = Mode::Outbox { rows, list };
                    }
                }
                KeyCode::Char('n') => {
                    if let Some(a) = app.acct().cloned() {
                        let rows = app.store.notifications(&a, NOTIFICATIONS_SHOWN)?;
                        let mut list = ListState::default();
                        list.select((!rows.is_empty()).then_some(0));
                        app.mode = Mode::Notifications { rows, list };
                    }
                }
                _ => {}
            }
        }
    }
    Ok(true)
}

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

fn draw(f: &mut Frame, app: &mut App) {
    let [header, body, status, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(f.area());

    let who = app
        .acct()
        .map(|a| format!("{} on {}", a.channel, a.hub))
        .unwrap_or_else(|| "no account".into());
    f.render_widget(
        Line::from(vec![
            " utsukta ".bold().reversed(),
            format!("  Feed · {who} · {} posts", app.rows.len()).into(),
        ]),
        header,
    );
    draw_status(f, app, status);
    let hint = match app.mode {
        Mode::Feed => {
            let mut k =
                " c post  r reply  l like  n notifications  o outbox  s sync  j/k move  q quit"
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
    };
    f.render_widget(Line::from(hint), keys);

    draw_feed(f, app, body);
    match &mut app.mode {
        Mode::Feed => {}
        Mode::Compose { target, text } => {
            let area = centered(body, 80, 70);
            let title = match target {
                Some((_, who)) => format!(" Reply to {who} "),
                None => " New post (BBCode) ".into(),
            };
            let mut t = Text::from(text.as_str());
            // ponytail: append-only editor (no cursor movement); a real one with the Compose view.
            t.push_span("▏".slow_blink());
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(t)
                    .wrap(Wrap { trim: false })
                    .block(Block::bordered().title(title)),
                area,
            );
        }
        Mode::Outbox { rows, list } => {
            let area = centered(body, 90, 70);
            let width = area.width.saturating_sub(4) as usize;
            let items: Vec<ListItem> = rows
                .iter()
                .map(|r| {
                    let state = match r.state {
                        OutboxState::Failed => "FAILED".bold(),
                        OutboxState::Unknown => "checking".into(),
                        OutboxState::RetryWait => "retrying".into(),
                        OutboxState::Sending => "sending".into(),
                        _ => "queued".into(),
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
                        format!("  {}", one_line(&what, width.saturating_sub(12))).into(),
                    ])];
                    if !r.last_error.is_empty() {
                        lines.push(
                            Line::from(format!("  {}", one_line(&r.last_error, width))).dim(),
                        );
                    }
                    ListItem::new(lines)
                })
                .collect();
            f.render_widget(Clear, area);
            let block = Block::bordered().title(" Outbox ");
            if items.is_empty() {
                f.render_widget(Paragraph::new("Nothing queued.").block(block), area);
            } else {
                f.render_stateful_widget(
                    List::new(items)
                        .block(block)
                        .highlight_style(Style::new().reversed()),
                    area,
                    list,
                );
            }
        }
        Mode::Notifications { rows, list } => {
            let area = centered(body, 90, 80);
            let width = area.width.saturating_sub(6) as usize;
            let items: Vec<ListItem> = rows
                .iter()
                .map(|n| {
                    // Unread is marked by text and weight, not colour alone.
                    let (mark, name) = if n.seen {
                        ("  ".into(), Span::from(n.name.clone()))
                    } else {
                        ("● ".bold(), Span::from(n.name.clone()).bold())
                    };
                    ListItem::new(vec![
                        Line::from(vec![mark, name, format!("  {}", short_time(&n.when)).dim()]),
                        Line::from(format!("  {}", one_line(&n.message, width))),
                    ])
                })
                .collect();
            f.render_widget(Clear, area);
            let block = Block::bordered().title(format!(" Notifications · {} unread ", app.unread));
            if items.is_empty() {
                f.render_widget(Paragraph::new("No notifications yet.").block(block), area);
            } else {
                f.render_stateful_widget(
                    List::new(items)
                        .block(block)
                        .highlight_style(Style::new().reversed()),
                    area,
                    list,
                );
            }
        }
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let mut spans: Vec<Span> = vec![" ".into()];
    match &app.daemon {
        Daemon::NotRunning => spans.push("daemon not running".bold()),
        Daemon::Running {
            online,
            last_sync,
            error,
        } => {
            spans.push(match online {
                Some(true) => "online".into(),
                Some(false) => "OFFLINE".bold(),
                None => "daemon starting".into(),
            });
            if let Some(t) = last_sync {
                spans.push(format!(" · synced {}", ago(*t)).dim());
            }
            if let Some(e) = error {
                spans.push(format!(" · {e}").bold());
            }
        }
    }
    if app.unread > 0 {
        spans.push(format!(" · {} unread (n)", app.unread).bold());
    }
    if app.queued > 0 {
        spans.push(format!(" · {} queued", app.queued).into());
    }
    if app.failed > 0 {
        spans.push(format!(" · {} FAILED (o)", app.failed).bold());
    }
    if let Some(n) = &app.notice {
        spans.push(format!("  │  {n}").into());
    }
    f.render_widget(Line::from(spans), area);
}

fn draw_feed(f: &mut Frame, app: &mut App, body: Rect) {
    if app.rows.is_empty() {
        let msg = if app.accounts.is_empty() {
            "No accounts. Run `utsukta login`."
        } else {
            "No cached posts. Press s to sync, or c to write one."
        };
        f.render_widget(Paragraph::new(msg).block(Block::bordered()), body);
        return;
    }

    // Side by side when there is room, stacked on narrow terminals.
    let [list_area, preview_area]: [Rect; 2] = if body.width >= 100 {
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(body)
    } else {
        Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(body)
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
                Span::from(r.author_name.clone()).bold(),
                format!("  {}", short_time(&r.commented)).dim(),
            ];
            if r.comment_count > 0 {
                meta.push(format!("  {}", count(r.comment_count, "reply", "replies")).dim());
            }
            if r.viewer_liked {
                meta.push("  ♥ liked".into());
            }
            match r.local_state.as_str() {
                "pending" => meta.push("  queued".italic()),
                "failed" => meta.push("  FAILED".bold()),
                _ => {}
            }
            ListItem::new(Text::from(vec![
                Line::from(meta),
                Line::from(format!("  {}", one_line(&summary, width))),
            ]))
        })
        .collect();
    f.render_stateful_widget(
        List::new(items)
            .block(Block::bordered().title(" Network "))
            .highlight_style(Style::new().reversed())
            .highlight_symbol("▌"),
        list_area,
        &mut app.list,
    );

    let Some(r) = app.selected() else {
        return;
    };
    let mut text = Text::default();
    if !r.title.is_empty() {
        text.push_line(Line::from(r.title.clone()).bold());
    }
    text.push_line(Line::from(vec![
        Span::from(r.author_name.clone()).bold(),
        format!(" <{}>", r.author_addr).dim(),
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
    text.push_line(meta.dim());
    text.push_line("");
    for l in plain_text(&r.body).lines() {
        text.push_line(l.to_owned());
    }
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Post ")),
        preview_area,
    );
}
