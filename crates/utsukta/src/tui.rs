//! Terminal UI. Reads SQLite and writes the outbox; never touches the network
//! (handoff §2.4). The daemon does the sending and tells us when data changed.

mod draw;
mod editor;
mod lcars;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use anyhow::{Result, bail};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::ListState;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use serde_json::Value;
use solidified_render::{ColorMode, Rendered, Theme, builtin_names};
use solidified_store::{
    Account, Action, ChatMessageRow, ChatRoomRow, ConnectionRow, ItemRow, NotificationRow,
    OutboxKind, OutboxRow, OutboxState, Sort, Store,
};

use crate::config::{FrameKind, UiConfig};
use crate::ipc;

/// ponytail: the feed loads one fixed window; paging on scroll comes with the real Feed view.
/// Chat messages kept on screen.
const CHAT_SHOWN: u32 = 500;
const FEED_WINDOW: u32 = 500;
/// The hub only ever returns its newest 50, so a few more covers history.
const NOTIFICATIONS_SHOWN: u32 = 100;
/// Rendered bodies kept for quick re-display (selection moves back and forth).
const RENDER_CACHE: usize = 64;

/// Keeps a selection valid after the list changed length.
fn clamp(list: &mut ListState, len: usize) {
    let sel = list.selected().unwrap_or(0);
    list.select((len > 0).then(|| sel.min(len - 1)));
}

enum Msg {
    Input(Event),
    Daemon(Value),
    DaemonGone,
    /// Once a minute, only while the LCARS frame shows its stardate clock.
    Tick,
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
        /// New posts only.
        title: editor::Editor,
        body: editor::Editor,
        title_focus: bool,
        /// Show the rendered BBCode next to the text (Ctrl+P).
        preview: bool,
        /// Edits since the draft was last saved (autosave, `AUTOSAVE_EVERY`).
        unsaved: u32,
    },
    Outbox {
        rows: Vec<OutboxRow>,
        list: ListState,
    },
    Notifications {
        rows: Vec<NotificationRow>,
        list: ListState,
    },
    Links {
        links: Vec<String>,
        list: ListState,
    },
    /// Synced folders: last results, held deletes, problem files.
    Files {
        scroll: u16,
    },
    /// Connections: filters, approve, connect (`n` opens `input`).
    /// Our channel's chat rooms.
    Chat {
        rooms: Vec<ChatRoomRow>,
        list: ListState,
    },
    /// One room: messages (cached + queued) and the line being typed.
    ChatRoom {
        room: ChatRoomRow,
        msgs: Vec<ChatMessageRow>,
        /// Our messages still in the outbox.
        queued: Vec<OutboxRow>,
        presence: String,
        me: String,
        input: editor::Editor,
        /// Rows scrolled up from the bottom.
        scroll: usize,
    },
    Connections {
        rows: Vec<ConnectionRow>,
        list: ListState,
        filter: ConnFilter,
        /// The "connect to" address being typed.
        input: Option<editor::Editor>,
    },
    /// A post and its comments, nested by reply.
    Thread {
        /// The top post first (depth 0), then comments depth-first.
        entries: Vec<(ItemRow, usize)>,
        sel: usize,
        scroll: u16,
        /// Selection the scroll was last fitted to (re-fit only when it moves).
        fitted: Option<usize>,
    },
}

/// Orders a thread for display: depth-first by reply (`thr_parent` → `mid`),
/// oldest first among siblings. Comments whose parent isn't cached hang off
/// the top, so nothing is ever hidden.
fn thread_entries(top: ItemRow, comments: Vec<ItemRow>) -> Vec<(ItemRow, usize)> {
    let mids: std::collections::HashSet<String> = comments.iter().map(|c| c.mid.clone()).collect();
    let mut by_parent: HashMap<String, Vec<ItemRow>> = HashMap::new();
    let mut orphans = Vec::new();
    for c in comments {
        if c.thr_parent == top.mid || mids.contains(&c.thr_parent) {
            by_parent.entry(c.thr_parent.clone()).or_default().push(c);
        } else {
            orphans.push(c);
        }
    }
    let mut out = Vec::new();
    // Explicit stack, so deep threads can't overflow the call stack; children
    // are pushed in reverse so they pop oldest first.
    let mut stack: Vec<(ItemRow, usize)> = orphans.into_iter().rev().map(|o| (o, 1)).collect();
    stack.push((top, 0));
    let mut seen = std::collections::HashSet::new();
    while let Some((it, depth)) = stack.pop() {
        if !seen.insert(it.uuid.clone()) {
            continue;
        }
        if let Some(kids) = by_parent.remove(&it.mid) {
            stack.extend(kids.into_iter().rev().map(|k| (k, depth + 1)));
        }
        out.push((it, depth));
    }
    // Unreachable from the top (a comment replying to itself, a reply cycle):
    // still shown, under the top, oldest first.
    let mut rest: Vec<ItemRow> = by_parent
        .into_values()
        .flatten()
        .filter(|c| !seen.contains(&c.uuid))
        .collect();
    rest.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.uuid.cmp(&b.uuid)));
    out.extend(rest.into_iter().map(|c| (c, 1)));
    out
}

/// The draft is saved every this many edits (and on every paste), so closing
/// the terminal mid-compose loses at most a few keystrokes.
const AUTOSAVE_EVERY: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnFilter {
    All,
    Pending,
    Forums,
}

impl ConnFilter {
    fn next(self) -> Self {
        match self {
            ConnFilter::All => ConnFilter::Pending,
            ConnFilter::Pending => ConnFilter::Forums,
            ConnFilter::Forums => ConnFilter::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ConnFilter::All => "all",
            ConnFilter::Pending => "pending requests",
            ConnFilter::Forums => "forums",
        }
    }

    fn keep(self, c: &ConnectionRow) -> bool {
        match self {
            ConnFilter::All => true,
            ConnFilter::Pending => c.pending,
            ConnFilter::Forums => c.is_forum,
        }
    }
}

/// Draft slot for a new post's title (bodies use "" for new posts, the parent uuid for replies).
const TITLE_DRAFT: &str = "#title";

/// Editing keys shared by the title and body fields.
fn edit_key(ed: &mut editor::Editor, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('w') if ctrl => ed.delete_word_back(),
        KeyCode::Char('u') if ctrl => ed.delete_to_start(),
        KeyCode::Char('k') if ctrl => ed.delete_to_end(),
        KeyCode::Char(c) if !ctrl => ed.insert_char(c),
        KeyCode::Enter => ed.insert_char('\n'),
        KeyCode::Backspace if ctrl => ed.delete_word_back(),
        KeyCode::Backspace => ed.backspace(),
        KeyCode::Delete => ed.delete(),
        KeyCode::Left if ctrl => ed.word_left(),
        KeyCode::Right if ctrl => ed.word_right(),
        KeyCode::Left => ed.left(),
        KeyCode::Right => ed.right(),
        KeyCode::Up => ed.vertical(-1),
        KeyCode::Down => ed.vertical(1),
        KeyCode::PageUp => ed.vertical(-10),
        KeyCode::PageDown => ed.vertical(10),
        KeyCode::Home if ctrl => ed.doc_start(),
        KeyCode::End if ctrl => ed.doc_end(),
        KeyCode::Home => ed.home(),
        KeyCode::End => ed.end(),
        _ => {}
    }
}

/// Key of a rendered body: uuid, edited, width, reveal.
type CacheKey = (String, String, u16, bool);

/// An inline image of the shown post, built for one width.
enum Img {
    Ready(Protocol),
    /// Not cached yet, undecodable, or too large to preview: the placeholder stays.
    Unavailable,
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
    // Look.
    theme: Theme,
    themes_dir: Option<PathBuf>,
    color: ColorMode,
    frame: FrameKind,
    /// Feed order (`S` cycles; `[ui] sort` sets the default).
    sort: Sort,
    /// The LCARS chrome was actually drawn (it falls back to plain on small terminals).
    lcars_drawn: bool,
    ticking: bool,
    // The post shown in the preview.
    shown: Option<String>,
    reveal: bool,
    scroll: u16,
    links: Vec<String>,
    cache: HashMap<CacheKey, Rendered>,
    // Inline images: only the shown post's, dropped when the selection changes.
    picker: Option<Picker>,
    media_dir: PathBuf,
    images: HashMap<(String, u16), Img>,
    /// `[[files]]` roots, for the Files view.
    roots: Vec<crate::files::Configured>,
    /// The open thread's top uuid, to return to after replying from it.
    thread_root: Option<String>,
    /// Feed limited to one author's posts: (address, name). Esc clears it.
    author_filter: Option<(String, String)>,
}

impl App {
    fn acct(&self) -> Option<&Account> {
        self.accounts.get(self.current)
    }

    fn reload(&mut self) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        self.rows = self
            .store
            .stream_sorted(&a, "network", self.sort, FEED_WINDOW, 0)?;
        if let Some((addr, _)) = &self.author_filter {
            self.rows.retain(|r| &r.author_addr == addr);
        }
        let open = self.store.outbox_open(&a)?;
        self.failed = open
            .iter()
            .filter(|r| r.state == OutboxState::Failed)
            .count();
        self.queued = open.len() - self.failed;
        clamp(&mut self.list, self.rows.len());
        self.unread = self.store.unseen_count(&a)?;
        // The daemon may have cached images we couldn't show before.
        self.images.retain(|_, i| matches!(i, Img::Ready(_)));
        match &mut self.mode {
            Mode::Outbox { rows, list } => {
                *rows = open;
                clamp(list, rows.len());
            }
            Mode::Notifications { rows, list } => {
                *rows = self.store.notifications(&a, NOTIFICATIONS_SHOWN)?;
                clamp(list, rows.len());
            }
            Mode::Connections {
                rows, list, filter, ..
            } => {
                *rows = self
                    .store
                    .connections(&a)?
                    .into_iter()
                    .filter(|c| filter.keep(c))
                    .collect();
                clamp(list, rows.len());
            }
            Mode::Chat { rooms, list } => {
                *rooms = self.store.chat_rooms(&a)?;
                clamp(list, rooms.len());
            }
            Mode::ChatRoom {
                room,
                msgs,
                queued,
                presence,
                me,
                ..
            } => {
                *msgs = self.store.chat_messages(&a, room.id, CHAT_SHOWN)?;
                let target = room.id.to_string();
                *queued = open
                    .into_iter()
                    .filter(|r| r.kind == OutboxKind::Chat && r.target == target)
                    .collect();
                (*presence, *me) = self.store.chat_presence(&a, room.id)?;
            }
            Mode::Thread { entries, sel, .. } => {
                let top = entries[0].0.uuid.clone();
                if let Some(t) = self.store.item(&a, &top)? {
                    let comments = self.store.thread(&a, &t.mid)?;
                    *entries = thread_entries(t, comments);
                    *sel = (*sel).min(entries.len() - 1);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Opens a post's thread and asks the daemon for its latest comments.
    fn open_thread(&mut self, top: ItemRow) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        let comments = if top.mid.is_empty() {
            Vec::new()
        } else {
            self.store.thread(&a, &top.mid)?
        };
        self.thread_root = Some(top.uuid.clone());
        let refresh = !top.uuid.starts_with("local:");
        let uuid = top.uuid.clone();
        self.mode = Mode::Thread {
            entries: thread_entries(top, comments),
            sel: 0,
            scroll: 0,
            fitted: None,
        };
        if refresh {
            match self.daemon {
                Daemon::Running { .. } => {
                    let _ = ipc::call_with(
                        &self.socket,
                        "fetch_thread",
                        serde_json::json!({ "uuid": uuid }),
                    );
                }
                Daemon::NotRunning => {
                    self.notice = Some("Cached comments; start the daemon for fresh ones.".into())
                }
            }
        }
        Ok(())
    }

    /// Tells the daemon what chat shows: rooms list (`room` None), one room, or
    /// nothing (`open` false). Without a daemon chat is read-only cache.
    fn chat_watch(&mut self, open: bool, room: Option<i64>) {
        let args = match (open, self.acct()) {
            (true, Some(a)) => {
                serde_json::json!({ "hub": a.hub, "channel": a.channel, "room": room })
            }
            _ => serde_json::json!({}),
        };
        // A daemon started after the TUI: pick it up here (as `s` does).
        if open && matches!(self.daemon, Daemon::NotRunning) {
            self.connect_daemon();
        }
        match self.daemon {
            Daemon::Running { .. } => {
                let _ = ipc::call_with(&self.socket, "chat_watch", args);
            }
            Daemon::NotRunning if open => {
                self.notice = Some("Cached chat; start the daemon for new messages.".into())
            }
            Daemon::NotRunning => {}
        }
    }

    fn open_chat(&mut self) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        let rooms = self.store.chat_rooms(&a)?;
        let mut list = ListState::default();
        list.select((!rooms.is_empty()).then_some(0));
        self.mode = Mode::Chat { rooms, list };
        self.chat_watch(true, None);
        Ok(())
    }

    fn open_room(&mut self, room: ChatRoomRow) -> Result<()> {
        let id = room.id;
        self.mode = Mode::ChatRoom {
            room,
            msgs: Vec::new(),
            queued: Vec::new(),
            presence: String::new(),
            me: String::new(),
            input: editor::Editor::new(""),
            scroll: 0,
        };
        self.reload()?;
        self.chat_watch(true, Some(id));
        Ok(())
    }

    /// Opens the Connections view (keeping a half-typed address if any).
    fn open_connections(
        &mut self,
        filter: ConnFilter,
        input: Option<editor::Editor>,
    ) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        let rows: Vec<ConnectionRow> = self
            .store
            .connections(&a)?
            .into_iter()
            .filter(|c| filter.keep(c))
            .collect();
        let mut list = ListState::default();
        list.select((!rows.is_empty()).then_some(0));
        if self.store.connections_age(&a)?.is_none() {
            self.notice = Some("No connection list cached yet: press s to sync.".into());
        }
        self.mode = Mode::Connections {
            rows,
            list,
            filter,
            input,
        };
        Ok(())
    }

    /// Opens the composer for a new post (`None`) or a reply, with any draft.
    fn compose(&mut self, target: Option<(String, String)>) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        let slot = target.as_ref().map(|t| t.0.clone()).unwrap_or_default();
        let mut body = editor::Editor::new(&self.store.draft(&a, &slot)?.unwrap_or_default());
        body.doc_end();
        let title = match target {
            None => {
                editor::Editor::single_line(&self.store.draft(&a, TITLE_DRAFT)?.unwrap_or_default())
            }
            Some(_) => editor::Editor::single_line(""),
        };
        self.mode = Mode::Compose {
            target,
            title,
            body,
            title_focus: false,
            preview: false,
            unsaved: 0,
        };
        Ok(())
    }

    /// Saves the open composer's text as a draft (title too, for new posts).
    fn save_compose_draft(&mut self) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        if let Mode::Compose {
            target,
            title,
            body,
            unsaved,
            ..
        } = &mut self.mode
        {
            let slot = target.as_ref().map(|t| t.0.clone()).unwrap_or_default();
            self.store.save_draft(&a, &slot, &body.text())?;
            if slot.is_empty() {
                self.store.save_draft(&a, TITLE_DRAFT, &title.text())?;
            }
            *unsaved = 0;
        }
        Ok(())
    }

    /// Leaves an overlay: back to the open thread if there is one, else the feed.
    fn back(&mut self) -> Result<()> {
        let top = match (self.thread_root.clone(), self.acct().cloned()) {
            (Some(u), Some(a)) => self.store.item(&a, &u)?,
            _ => None,
        };
        match top {
            Some(t) => {
                let notice = self.notice.take();
                self.open_thread(t)?;
                if notice.is_some() {
                    self.notice = notice;
                }
            }
            None => self.mode = Mode::Feed,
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

    fn set_theme(&mut self, id: &str) {
        match Theme::load(id, self.themes_dir.as_deref(), self.color) {
            Ok(t) => {
                self.notice = Some(format!(
                    "Theme: {} (set [ui] theme = \"{id}\" in config.toml to keep it)",
                    t.name
                ));
                self.theme = t;
                self.cache.clear();
            }
            Err(e) => self.notice = Some(e),
        }
    }

    /// The LCARS clock needs a redraw per minute; nothing else ticks.
    fn start_tick(&mut self) {
        if self.ticking {
            return;
        }
        self.ticking = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            loop {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                std::thread::sleep(Duration::from_secs(60 - secs % 60));
                if tx.send(Msg::Tick).is_err() {
                    return;
                }
            }
        });
    }

    fn open_link(&mut self, n: usize) {
        self.notice = Some(match self.links.get(n.wrapping_sub(1)) {
            Some(url) => match open_url(url) {
                Ok(()) => format!("Opened {url}"),
                Err(e) => format!("Couldn't open {url}: {e}"),
            },
            None => format!("No link [{n}] in this post."),
        });
    }
}

/// Opens an http(s)/mailto URL in the system browser. Other schemes are refused:
/// links come from posts, i.e. from strangers.
fn open_url(url: &str) -> Result<()> {
    let lower = url.to_ascii_lowercase();
    if !["http://", "https://", "mailto:"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        bail!("only http, https and mailto links are opened");
    }
    // No shell anywhere: the URL is one argument, never parsed by `cmd` or `sh`.
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("open");
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = Command::new("xdg-open");
    let mut child = cmd
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Reap it so it doesn't linger as a zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub fn run(
    store: Store,
    accounts: Vec<Account>,
    socket: PathBuf,
    media_dir: PathBuf,
    ui: &UiConfig,
    roots: Vec<crate::files::Configured>,
) -> Result<()> {
    let color = ui.color.mode();
    let themes_dir = crate::config::themes_dir();
    // Fail before entering the alternate screen, so the message is readable.
    let theme = Theme::load(&ui.theme, themes_dir.as_deref(), color).map_err(anyhow::Error::msg)?;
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
        theme,
        themes_dir,
        color,
        frame: ui.frame,
        sort: ui.sort.sort(),
        lcars_drawn: false,
        ticking: false,
        shown: None,
        reveal: false,
        scroll: 0,
        links: Vec::new(),
        cache: HashMap::new(),
        picker: None,
        media_dir,
        images: HashMap::new(),
        roots,
        thread_root: None,
        author_filter: None,
    };
    app.reload()?;
    app.connect_daemon();
    if app.frame == FrameKind::Lcars {
        app.start_tick();
    }

    let mut terminal = ratatui::init();
    // Pastes arrive as one event (no Enter per line), see `Event::Paste`.
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::EnableBracketedPaste
    );
    // The image protocol query must run after entering the alternate screen and
    // before anything reads terminal input (ratatui-image's rule).
    if ui.images {
        let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());
        // Halfblocks are nothing but colour; with NO_COLOR keep the placeholders.
        let usable =
            !(picker.protocol_type() == ProtocolType::Halfblocks && color == ColorMode::None);
        app.picker = usable.then_some(picker);
    }

    // Input on its own thread so one blocking `recv` waits for keys and daemon
    // events alike: no polling, ~0% CPU when idle.
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if tx.send(Msg::Input(ev)).is_err() {
                break;
            }
        }
    });

    let result = event_loop(&mut terminal, &mut app, &rx);
    let _ = ratatui::crossterm::execute!(
        std::io::stdout(),
        ratatui::crossterm::event::DisableBracketedPaste
    );
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App, rx: &Receiver<Msg>) -> Result<()> {
    loop {
        terminal.draw(|f| draw::draw(f, app))?;
        match rx.recv()? {
            Msg::Input(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                if !on_key(app, key)? {
                    return Ok(());
                }
            }
            Msg::Input(Event::Paste(text)) => {
                if let Mode::Compose {
                    title,
                    body,
                    title_focus,
                    ..
                } = &mut app.mode
                {
                    if *title_focus { title } else { body }.insert_str(&text);
                }
                // A paste is a lot of text at once: keep it safe straight away.
                if matches!(app.mode, Mode::Compose { .. }) {
                    app.save_compose_draft()?;
                }
            }
            Msg::Input(_) | Msg::Tick => {} // resize, clock: just redraw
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

fn list_keys(list: &mut ListState, code: KeyCode) {
    match code {
        KeyCode::Char('j') | KeyCode::Down => list.select_next(),
        KeyCode::Char('k') | KeyCode::Up => list.select_previous(),
        _ => {}
    }
}

/// Returns false to quit.
fn on_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        return Ok(false);
    }
    match &mut app.mode {
        Mode::Compose {
            target,
            title,
            body,
            title_focus,
            preview,
            unsaved,
        } => match key.code {
            KeyCode::Char('s') if ctrl => {
                if body.is_blank() {
                    app.notice = Some("Nothing to send.".into());
                    return Ok(true);
                }
                let text = body.text();
                let (action, draft) = match target.take() {
                    Some((parent, _)) => (
                        Action::Comment {
                            parent: parent.clone(),
                            body: text,
                        },
                        parent,
                    ),
                    None => (
                        Action::Post {
                            title: title.text().trim().to_owned(),
                            body: text,
                        },
                        String::new(),
                    ),
                };
                if let Some(a) = app.acct().cloned() {
                    app.store.save_draft(&a, &draft, "")?;
                    if draft.is_empty() {
                        app.store.save_draft(&a, TITLE_DRAFT, "")?;
                    }
                }
                app.notice = None;
                app.mode = Mode::Feed;
                app.enqueue(action)?;
                app.back()?;
            }
            KeyCode::Esc => {
                // Never lose typed text: body and title go to drafts.
                let draft = target.as_ref().map(|t| t.0.clone()).unwrap_or_default();
                let (text, title_text) = (body.text(), title.text());
                if let Some(a) = app.acct().cloned() {
                    app.store.save_draft(&a, &draft, &text)?;
                    if draft.is_empty() {
                        app.store.save_draft(&a, TITLE_DRAFT, &title_text)?;
                    }
                    if !text.trim().is_empty() || !title_text.trim().is_empty() {
                        app.notice = Some("Draft saved.".into());
                    }
                }
                app.back()?;
            }
            KeyCode::Char('p') if ctrl => *preview = !*preview,
            KeyCode::Tab | KeyCode::BackTab if target.is_none() => *title_focus = !*title_focus,
            KeyCode::Enter if *title_focus => *title_focus = false,
            _ => {
                edit_key(if *title_focus { title } else { body }, key);
                *unsaved += 1;
                if *unsaved >= AUTOSAVE_EVERY {
                    app.save_compose_draft()?;
                }
            }
        },
        Mode::Outbox { rows, list } => {
            let sel = list.selected().and_then(|i| rows.get(i)).cloned();
            match key.code {
                KeyCode::Esc | KeyCode::Char('o') | KeyCode::Char('q') => app.mode = Mode::Feed,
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
                        } else if matches!(r.kind, OutboxKind::Post | OutboxKind::Comment) {
                            // Only typed text goes to drafts (Store::discard).
                            "Discarded; the text is kept in your drafts.".into()
                        } else {
                            "Discarded.".into()
                        });
                        app.reload()?;
                    }
                }
                c => list_keys(list, c),
            }
        }
        Mode::Notifications { rows, list } => {
            let sel = list.selected().and_then(|i| rows.get(i)).cloned();
            match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => app.mode = Mode::Feed,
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
                c => list_keys(list, c),
            }
        }
        Mode::Chat { rooms, list } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('C') => {
                app.mode = Mode::Feed;
                app.chat_watch(false, None);
            }
            KeyCode::Enter => {
                if let Some(r) = list.selected().and_then(|i| rooms.get(i)).cloned() {
                    app.open_room(r)?;
                }
            }
            c => list_keys(list, c),
        },
        Mode::ChatRoom {
            room,
            input,
            scroll,
            ..
        } => match key.code {
            KeyCode::Esc => app.open_chat()?,
            KeyCode::PageUp => *scroll += 10,
            KeyCode::PageDown => *scroll = scroll.saturating_sub(10),
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                if !input.is_blank() {
                    let action = Action::Chat {
                        room: room.id,
                        body: input.text(),
                    };
                    *input = editor::Editor::new("");
                    *scroll = 0;
                    app.enqueue(action)?;
                }
            }
            _ => edit_key(input, key),
        },
        Mode::Connections {
            rows,
            list,
            filter,
            input,
        } => {
            if let Some(ed) = input {
                match key.code {
                    KeyCode::Esc => *input = None,
                    KeyCode::Enter => {
                        let address = ed.text().trim().to_owned();
                        if address.is_empty() {
                            *input = None;
                        } else {
                            let f = *filter;
                            app.enqueue(Action::Connect {
                                address: address.clone(),
                            })?;
                            app.open_connections(f, None)?;
                            app.notice = Some(format!("Connection request to {address} queued."));
                        }
                    }
                    _ => edit_key(ed, key),
                }
                return Ok(true);
            }
            let sel = list.selected().and_then(|i| rows.get(i)).cloned();
            match key.code {
                KeyCode::Esc | KeyCode::Char('P') | KeyCode::Char('q') => app.mode = Mode::Feed,
                KeyCode::Char('f') => {
                    let next = filter.next();
                    app.open_connections(next, None)?;
                }
                KeyCode::Char('n') => *input = Some(editor::Editor::single_line("")),
                KeyCode::Char('a') => match sel {
                    Some(c) if c.pending => {
                        let f = *filter;
                        app.enqueue(Action::Approve { id: c.id })?;
                        app.open_connections(f, None)?;
                        app.notice = Some(format!("Approving {}.", c.name));
                    }
                    Some(c) => app.notice = Some(format!("{} isn't waiting for approval.", c.name)),
                    None => {}
                },
                KeyCode::Enter => {
                    if let Some(c) = sel {
                        app.author_filter = Some((c.address.clone(), c.name.clone()));
                        app.mode = Mode::Feed;
                        app.list.select(Some(0));
                        app.reload()?;
                        if app.rows.is_empty() {
                            app.notice = Some(format!("No cached posts by {}.", c.name));
                        }
                    }
                }
                c => list_keys(list, c),
            }
        }
        Mode::Thread {
            entries,
            sel,
            scroll,
            ..
        } => {
            let picked = entries.get(*sel).map(|e| e.0.clone());
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.thread_root = None;
                    app.mode = Mode::Feed;
                }
                KeyCode::Char('j') | KeyCode::Down => *sel = (*sel + 1).min(entries.len() - 1),
                KeyCode::Char('k') | KeyCode::Up => *sel = sel.saturating_sub(1),
                KeyCode::Char('g') | KeyCode::Home => *sel = 0,
                KeyCode::Char('G') | KeyCode::End => *sel = entries.len() - 1,
                KeyCode::Char('J') | KeyCode::Char(' ') | KeyCode::PageDown => {
                    *scroll = scroll.saturating_add(3)
                }
                KeyCode::Char('K') | KeyCode::PageUp => *scroll = scroll.saturating_sub(3),
                KeyCode::Char('v') => app.reveal = !app.reveal,
                KeyCode::Char('L') => {
                    let mut list = ListState::default();
                    list.select((!app.links.is_empty()).then_some(0));
                    app.mode = Mode::Links {
                        links: app.links.clone(),
                        list,
                    };
                }
                KeyCode::Char(c @ '1'..='9') => app.open_link(c as usize - '0' as usize),
                KeyCode::Char('r') => {
                    if let Some(it) = picked {
                        app.compose(Some((it.uuid, it.author_name)))?;
                    }
                }
                KeyCode::Char('l') => {
                    if let Some(it) = picked {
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
                _ => {}
            }
        }
        Mode::Files { scroll } => match key.code {
            KeyCode::Esc | KeyCode::Char('F') | KeyCode::Char('q') => app.mode = Mode::Feed,
            KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::Char('D') => {
                app.notice = Some(match app.daemon {
                    Daemon::Running { .. } => match ipc::call(&app.socket, "confirm_deletes") {
                        Ok(_) => "Held deletes confirmed; the daemon runs them now.".into(),
                        Err(e) => format!("{e}"),
                    },
                    Daemon::NotRunning => {
                        "No daemon: run `utsukta files sync --confirm-deletes`.".into()
                    }
                });
            }
            _ => {}
        },
        Mode::Links { list, .. } => match key.code {
            KeyCode::Esc | KeyCode::Char('L') | KeyCode::Char('q') => app.mode = Mode::Feed,
            KeyCode::Enter => {
                let n = list.selected().map_or(0, |i| i + 1);
                app.open_link(n);
            }
            KeyCode::Char(c @ '1'..='9') => app.open_link(c as usize - '0' as usize),
            c => list_keys(list, c),
        },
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
                KeyCode::Esc if app.author_filter.is_some() => {
                    app.author_filter = None;
                    app.reload()?;
                }
                KeyCode::Char('q') | KeyCode::Esc => return Ok(false),
                KeyCode::Char('j') | KeyCode::Down => move_by(app, 1),
                KeyCode::Char('k') | KeyCode::Up => move_by(app, -1),
                KeyCode::PageDown => move_by(app, 10),
                KeyCode::PageUp => move_by(app, -10),
                KeyCode::Char('g') | KeyCode::Home => move_by(app, isize::MIN),
                KeyCode::Char('G') | KeyCode::End => move_by(app, isize::MAX),
                // Scroll the post; draw() clamps to its length.
                KeyCode::Char('J') | KeyCode::Char(' ') => {
                    app.scroll = app.scroll.saturating_add(3)
                }
                KeyCode::Char('K') => app.scroll = app.scroll.saturating_sub(3),
                KeyCode::Char('v') => {
                    app.reveal = !app.reveal;
                    app.scroll = 0;
                }
                KeyCode::Char('L') => {
                    let mut list = ListState::default();
                    list.select((!app.links.is_empty()).then_some(0));
                    app.mode = Mode::Links {
                        links: app.links.clone(),
                        list,
                    };
                }
                KeyCode::Char(c @ '1'..='9') => app.open_link(c as usize - '0' as usize),
                KeyCode::Char('t') => {
                    let names = builtin_names();
                    let i = names
                        .iter()
                        .position(|n| *n == app.theme.id)
                        .map_or(0, |i| i + 1);
                    let next = names[i % names.len()].clone();
                    app.set_theme(&next);
                }
                KeyCode::Char('f') => {
                    app.frame = match app.frame {
                        FrameKind::Plain => FrameKind::Lcars,
                        FrameKind::Lcars => FrameKind::Plain,
                    };
                    if app.frame == FrameKind::Lcars {
                        app.start_tick();
                    }
                }
                KeyCode::Char('R') => app.reload()?,
                KeyCode::Tab if app.accounts.len() > 1 => {
                    app.current = (app.current + 1) % app.accounts.len();
                    app.list.select(Some(0));
                    app.reload()?;
                }
                KeyCode::Char('c') => app.compose(None)?,
                KeyCode::Char('r') => {
                    if let Some(it) = app.selected().cloned() {
                        app.compose(Some((it.uuid, it.author_name)))?;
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
                KeyCode::Char('F') => app.mode = Mode::Files { scroll: 0 },
                KeyCode::Char('S') => {
                    app.sort = app.sort.next();
                    app.list.select(Some(0));
                    app.reload()?;
                    app.notice = Some(format!(
                        "Sorted by {} ([ui] sort = \"{}\" in config.toml to keep it)",
                        app.sort.label(),
                        app.sort.name()
                    ));
                }
                KeyCode::Char('P') => app.open_connections(ConnFilter::All, None)?,
                KeyCode::Char('C') => app.open_chat()?,
                KeyCode::Enter => {
                    if let Some(it) = app.selected().cloned() {
                        app.open_thread(it)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn c(uuid: &str, thr: &str, created: &str) -> ItemRow {
        ItemRow {
            uuid: uuid.into(),
            mid: format!("m-{uuid}"),
            parent_mid: "m-top".into(),
            thr_parent: format!("m-{thr}"),
            created: created.into(),
            ..Default::default()
        }
    }

    #[test]
    fn threads_nest_by_reply_oldest_first() {
        let top = ItemRow {
            uuid: "top".into(),
            mid: "m-top".into(),
            ..Default::default()
        };
        let comments = vec![
            c("a", "top", "1"),
            c("b", "top", "2"),
            c("a1", "a", "3"),
            c("a1x", "a1", "4"),
            c("lost", "gone", "5"), // parent not cached
            c("self", "self", "6"), // malformed: replies to itself
        ];
        let got: Vec<(String, usize)> = thread_entries(top, comments)
            .into_iter()
            .map(|(i, d)| (i.uuid, d))
            .collect();
        let want = [
            ("top", 0),
            ("a", 1),
            ("a1", 2),
            ("a1x", 3),
            ("b", 1),
            ("lost", 1),
            ("self", 1),
        ];
        assert_eq!(
            got,
            want.map(|(u, d)| (u.to_owned(), d)),
            "nothing lost, no loops"
        );
    }
}
