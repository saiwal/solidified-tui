//! Terminal UI. Reads SQLite and writes the outbox; never touches the network
//! (handoff §2.4). The daemon does the sending and tells us when data changed.

mod calendar;
mod collection;
mod directory;
mod draw;
mod editor;
mod jellyfin;
mod nav;
mod notepad;
mod palette;
mod photos;
mod post;
mod recipients;
mod settings;
mod widgets;
mod widgets_gen;
mod wiki;
mod windows;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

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

use crate::config::{FeedView, UiConfig};
use crate::ipc;
use nav::{Module, Target};
use widgets::{Act, Filter, Kind, Placed, Pomo, WKey};
use windows::{Popup, Win, WinKind, WinMode};

/// ponytail: the feed loads one fixed window; paging on scroll comes with the real Feed view.
/// Chat messages kept on screen.
const CHAT_SHOWN: u32 = 500;
const FEED_WINDOW: u32 = 500;
/// The hub only ever returns its newest 50, so a few more covers history.
const NOTIFICATIONS_SHOWN: u32 = 100;
/// Rendered bodies kept for quick re-display (selection moves back and forth).
const RENDER_CACHE: usize = 64;
/// Widget documents older than this (seconds) are fetched again when shown.
/// How often a TUI without a daemon looks for one (a failed connect to a
/// local socket costs next to nothing).
const DAEMON_RETRY: Duration = Duration::from_secs(10);
const DOC_STALE: i64 = 10 * 60;

/// The account's own address (`channel@host`), as authors appear on items.
fn my_address(a: &Account) -> String {
    format!(
        "{}@{}",
        a.channel,
        a.hub.split("://").nth(1).unwrap_or(&a.hub)
    )
}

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

/// Which panel has the keyboard (Tab cycles, like lazygit's panels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Nav,
    /// The module's own view.
    Main,
    /// A widget on the current page (registry id, placement).
    Widget(WKey),
    /// A docked window (its id).
    Window(u64),
}

/// The widgets of the current page, by slot (module content widgets left out).
struct Page {
    top: Vec<Placed>,
    footer: Vec<Placed>,
    right: Vec<Placed>,
    left_bottom: Vec<Placed>,
}

impl Page {
    fn all(&self) -> impl Iterator<Item = &Placed> {
        [&self.top, &self.footer, &self.right, &self.left_bottom]
            .into_iter()
            .flatten()
    }

    fn find(&self, k: WKey) -> Option<&Placed> {
        self.all().find(|p| p.wkey() == k)
    }

    fn find_key(&self, key: &str) -> Option<&Placed> {
        self.all().find(|p| p.key == key)
    }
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
    Outbox {
        rows: Vec<OutboxRow>,
        list: ListState,
    },
    Notifications {
        rows: Vec<NotificationRow>,
        list: ListState,
    },
    /// Synced folders: last results, held deletes, problem files.
    Files {
        scroll: u16,
    },
    /// HQ: a page made only of widgets (no view of its own).
    Hq,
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
    Calendar(calendar::Cal),
    /// Selected note (index into `notepad::notes`).
    Notepad {
        sel: usize,
    },
    Wiki(wiki::Wiki),
    Directory(directory::Dir),
    Photos(photos::Photos),
    Jellyfin(jellyfin::Jf),
    /// The articles or cards page: selected item, reader scroll.
    Collection {
        coll: collection::Coll,
        sel: usize,
        scroll: u16,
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
    const ALL: [ConnFilter; 3] = [ConnFilter::All, ConnFilter::Pending, ConnFilter::Forums];

    /// The neighbour in the header's switcher (`step` ±1, wrapping).
    fn step(self, step: isize) -> Self {
        let i = Self::ALL.iter().position(|f| *f == self).unwrap_or(0) as isize;
        Self::ALL[(i + step).rem_euclid(Self::ALL.len() as isize) as usize]
    }

    fn label(self) -> &'static str {
        match self {
            ConnFilter::All => "All",
            ConnFilter::Pending => "Pending",
            ConnFilter::Forums => "Forums",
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
    /// The current message, shown as a toast (`draw::toast`) until
    /// `toast_until`; every view sets it, `sync_toast` times it.
    notice: Option<String>,
    /// The toast's text and when it goes away.
    toast: Option<(String, Instant)>,
    socket: PathBuf,
    tx: Sender<Msg>,
    // Look.
    theme: Theme,
    themes_dir: Option<PathBuf>,
    color: ColorMode,
    /// Feed order (`S` cycles; `[ui] sort` sets the default).
    sort: Sort,
    /// Cards or list (`V`; `[ui] view`).
    view: FeedView,
    /// First card on screen (cards view scrolls by whole cards).
    card_top: usize,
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
    /// Widget pictures: (url, width, height) → decoded (`draw::draw_thumb`).
    thumbs: HashMap<(String, u16, u16), Img>,
    /// Author picture URL by item uuid (parsed once from `raw_json`).
    photos: HashMap<String, Option<String>>,
    /// `[[files]]` roots, for the Files view.
    roots: Vec<crate::files::Configured>,
    /// Feed limited to one author's posts: (address, name). Esc clears it.
    author_filter: Option<(String, String)>,
    /// `"network"`, `"direct"` for direct messages (`H` toggles), or
    /// `"channel"` for our own wall.
    stream: &'static str,
    /// Feed replaced by cached items matching this (`/`). Esc clears it.
    search: Option<String>,
    /// The search being typed.
    search_input: Option<editor::Editor>,
    focus: Focus,
    /// The nav column, from the cached `/spa/nav`.
    nav: Vec<nav::Group>,
    /// Selected nav entry, counted across groups.
    nav_sel: usize,
    /// The shared widget layout (`None`: never customised; defaults apply).
    layout: Option<Value>,
    /// Saved searches: (label, search text).
    saved: Vec<(String, String)>,
    /// Local stream filters (Stream Filters widget), all must match.
    filters: Vec<Filter>,
    /// Selection per widget.
    wstate: HashMap<WKey, ListState>,
    /// Pomodoro timers, by instance key.
    pomodoro: HashMap<String, Pomo>,
    /// Saved searches by id (for saved-search post widgets): (id, label).
    saved_ids: Vec<(i64, String)>,
    /// The hub's `dislike` feature is on: dislike counts are shown.
    dislike: bool,
    /// Opened posts and composers, bottom to top.
    windows: Vec<Win>,
    next_win: u64,
    /// How posts and composers open (the web's settings).
    post_mode: WinMode,
    composer_mode: WinMode,
    popup: Option<Popup>,
    /// Widget documents asked of the daemon, and when (rate limit).
    asked: HashMap<String, Instant>,
    /// The daemon's Jellyfin player state (`player` events, `crate::player`).
    player: Value,
}

impl App {
    fn acct(&self) -> Option<&Account> {
        self.accounts.get(self.current)
    }

    fn reload(&mut self) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        self.rows = match &self.search {
            Some(q) => self.store.search(&a, q, FEED_WINDOW)?,
            None => self
                .store
                .stream_sorted(&a, self.stream, self.sort, FEED_WINDOW, 0)?,
        };
        if self.search.is_none() && self.stream == "channel" {
            // Pinned posts lead the wall, as on the web (stable: order kept).
            self.rows.sort_by_key(|r| !r.flags.contains("\"pinned\""));
        }
        if let Some((addr, _)) = &self.author_filter {
            self.rows.retain(|r| &r.author_addr == addr);
        }
        if !self.filters.is_empty() {
            let me = my_address(&a);
            let f = self.filters.clone();
            self.rows.retain(|r| f.iter().all(|f| f.keep(r, &me)));
        }
        let open = self.store.outbox_open(&a)?;
        self.failed = open
            .iter()
            .filter(|r| r.state == OutboxState::Failed)
            .count();
        self.queued = open.len() - self.failed;
        clamp(&mut self.list, self.rows.len());
        self.unread = self.store.unseen_count(&a)?;
        let doc = self
            .store
            .doc(&a, "nav")?
            .and_then(|(v, _)| serde_json::from_str::<Value>(&v).ok());
        let overrides = self
            .store
            .doc(&a, "spa_prefs")?
            .and_then(|(v, _)| serde_json::from_str::<Value>(&v).ok())
            .map(|p| nav::frontend_overrides(&p["disabled_frontend_modules"]))
            .unwrap_or_default();
        self.nav = nav::build(doc.as_ref(), &a.hub, &overrides);
        let doc = |k: &str| -> Result<Option<Value>> {
            Ok(self
                .store
                .doc(&a, k)?
                .and_then(|(v, _)| serde_json::from_str::<Value>(&v).ok()))
        };
        self.layout = doc("widget_layout")?;
        self.dislike = doc("features")?
            .and_then(|v| Some(v.as_array()?.iter().any(|f| f == "dislike")))
            .unwrap_or(false);
        let saved = doc("saved_searches")?;
        self.saved = widgets::saved_searches(saved.as_ref());
        self.saved_ids = saved
            .as_ref()
            .and_then(Value::as_array)
            .map(|v| {
                v.iter()
                    .filter_map(|s| Some((s["id"].as_i64()?, s["label"].as_str()?.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        // Queued saves show at once; queued removals are gone already.
        for r in &open {
            match r.kind {
                OutboxKind::SavedSearchAdd if !self.saved.iter().any(|s| s.0 == r.target) => {
                    let q: Value = serde_json::from_str(&r.body).unwrap_or_default();
                    let q = q["search"].as_str().unwrap_or(&r.target).to_owned();
                    self.saved.insert(0, (r.target.clone(), q));
                }
                OutboxKind::SavedSearchDelete => {
                    let gone: Vec<String> = self
                        .saved_ids
                        .iter()
                        .filter(|(id, _)| id.to_string() == r.target)
                        .map(|(_, l)| l.clone())
                        .collect();
                    self.saved.retain(|s| !gone.contains(&s.0));
                }
                _ => {}
            }
        }
        let prefs = doc("spa_prefs")?.unwrap_or_default();
        self.post_mode = WinMode::parse(prefs["post_mode"].as_str().unwrap_or(""));
        self.composer_mode = WinMode::parse(prefs["composer_mode"].as_str().unwrap_or(""));
        for w in &mut self.windows {
            if let WinKind::Thread { entries, sel, .. } = &mut w.kind {
                let top = entries[0].0.uuid.clone();
                if let Some(t) = self.store.item(&a, &top)? {
                    let comments = self.store.thread(&a, &t.mid)?;
                    *entries = thread_entries(t, comments);
                    *sel = (*sel).min(entries.len() - 1);
                }
            }
        }
        // The daemon may have cached images we couldn't show before.
        self.images.retain(|_, i| matches!(i, Img::Ready(_)));
        self.thumbs.retain(|_, i| matches!(i, Img::Ready(_)));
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
            _ => {}
        }
        self.want_docs(&a);
        Ok(())
    }

    /// Enter on a pomodoro: start, pause, resume, or begin the next phase.
    fn pomodoro_step(&mut self, key: &str) {
        let Some(p) = self.page().find_key(key).cloned() else {
            return;
        };
        let work = widgets::minutes(&p.config["work"], 25);
        let rest = widgets::minutes(&p.config["break"], 5);
        let st = self.pomodoro.entry(key.to_owned()).or_insert(Pomo {
            work: true,
            left: work,
            since: None,
        });
        if st.remaining().is_zero() {
            st.work = !st.work;
            st.left = if st.work { work } else { rest };
            st.since = Some(Instant::now());
        } else if st.since.is_some() {
            st.left = st.remaining();
            st.since = None;
        } else {
            st.since = Some(Instant::now());
        }
    }

    /// How long the event loop may sleep: a visible running pomodoro ticks
    /// every second, a clock or countdown every minute, a missing daemon is
    /// looked for every `DAEMON_RETRY`, else no timer at all.
    fn tick(&self) -> Option<Duration> {
        let p = self.page();
        let all = [&p.top, &p.footer, &p.right, &p.left_bottom];
        let placed = all.iter().flat_map(|v| v.iter());
        let mut tick = matches!(self.daemon, Daemon::NotRunning).then_some(DAEMON_RETRY);
        if let Some((_, until)) = &self.toast {
            let t = until.saturating_duration_since(Instant::now());
            tick = Some(tick.map_or(t, |x| x.min(t)));
        }
        for w in placed {
            match w.kind() {
                Kind::Pomodoro if self.pomodoro.get(&w.key).is_some_and(|s| s.since.is_some()) => {
                    return Some(Duration::from_secs(1));
                }
                Kind::Clock => {
                    let secs = chrono::Utc::now().timestamp().rem_euclid(60) as u64;
                    let t = Duration::from_secs(60 - secs);
                    tick = Some(tick.map_or(t, |x| x.min(t)));
                }
                _ => {}
            }
        }
        tick
    }

    /// Times the toast: a new notice shows for 4 s (the web's default), longer
    /// for long text (about 15 characters a second), then clears itself.
    fn sync_toast(&mut self) {
        let now = Instant::now();
        match (&self.notice, &self.toast) {
            (None, _) => self.toast = None,
            (Some(n), Some((t, until))) if n == t => {
                if *until <= now {
                    self.notice = None;
                    self.toast = None;
                }
            }
            (Some(n), _) => {
                let secs = (n.chars().count() as u64 / 15).max(4);
                self.toast = Some((n.clone(), now + Duration::from_secs(secs)));
            }
        }
    }

    /// Asks the daemon for the hub documents this page's widgets show, when
    /// missing or older than `DOC_STALE`; each at most every 5 s, so reloads
    /// while a fetch is in flight don't ask twice (a failed fetch sends no
    /// event, so nothing loops).
    /// The hub docs the main view itself shows (widgets aside).
    fn view_docs(&self) -> Vec<String> {
        match &self.mode {
            Mode::Calendar(c) => vec![c.doc()],
            Mode::Notepad { .. } => vec!["notes".into()],
            Mode::Collection {
                coll: collection::Coll::Webpages,
                sel,
                ..
            } => std::iter::once("webpages".to_owned())
                .chain(collection::webpage_doc(self, *sel))
                .collect(),
            Mode::Collection { coll, .. } => vec![coll.plural().into()],
            Mode::Wiki(v) => v.docs(self),
            Mode::Directory(d) => vec![d.doc()],
            Mode::Photos(p) => vec![p.doc()],
            Mode::Jellyfin(_) => vec!["jf_np".into()],
            Mode::Feed if self.stream == "pubstream" => vec!["pubstream".into()],
            Mode::Feed if self.stream == "direct" => vec!["dm_recipients".into()],
            _ => Vec::new(),
        }
    }

    pub(super) fn want_docs(&mut self, a: &Account) {
        if !matches!(self.daemon, Daemon::Running { .. }) {
            return;
        }
        let p = self.page();
        let month = self.view_docs();
        let mut docs = Vec::new();
        for d in [p.top, p.footer, p.right, p.left_bottom]
            .concat()
            .iter()
            .filter_map(widgets::doc_name)
            .chain(month)
        {
            let age = self
                .store
                .doc(a, &format!("w:{d}"))
                .ok()
                .flatten()
                .map(|(_, age)| age);
            if age.is_some_and(|age| age <= DOC_STALE) {
                // Answered: a later loss (a sent write drops it) asks at once.
                self.asked.remove(&d);
            } else if self
                .asked
                .get(&d)
                .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
            {
                docs.push(d);
            }
        }
        docs.dedup();
        if docs.is_empty() {
            return;
        }
        for d in &docs {
            self.asked.insert(d.clone(), Instant::now());
        }
        let args = serde_json::json!({ "hub": a.hub, "channel": a.channel, "docs": docs });
        let _ = ipc::call_with(&self.socket, "fetch_docs", args);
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
            self.player = ipc::call(&self.socket, "jf_state").unwrap_or_default();
            self.daemon = Daemon::Running {
                online: None,
                last_sync: None,
                error: None,
            };
        }
        ok
    }

    /// A daemon started after the TUI (or restarted): connect, then catch up
    /// on what it may have changed and on this page's docs.
    fn find_daemon(&mut self) -> Result<()> {
        if matches!(self.daemon, Daemon::NotRunning) && self.connect_daemon() {
            self.reload()?;
            if let Some(a) = self.acct().cloned() {
                self.want_docs(&a);
            }
        }
        Ok(())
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
            self.notice =
                Some("Queued. No daemon: it is sent at the next `solidified-tui sync`.".into());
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

    /// The current page's widgets, from the shared layout or the defaults.
    fn page(&self) -> Page {
        let m = self.module().web_id();
        let get = |slot: &str| -> Vec<Placed> {
            widgets::slot(self.layout.as_ref(), m, slot)
                .into_iter()
                .filter(|w| w.kind() != Kind::Content)
                .collect()
        };
        let mut top = get("header");
        top.extend(get("contentTop"));
        let mut p = Page {
            top,
            footer: get("footer"),
            right: get("right"),
            left_bottom: get("leftBottom"),
        };
        widgets::number([&mut p.left_bottom, &mut p.top, &mut p.footer, &mut p.right]);
        p
    }

    /// Tab order: nav, widgets above the view, the view, widgets below it,
    /// then the widget column. "Web only" stubs are skipped.
    fn focus_order(&self) -> Vec<Focus> {
        let p = self.page();
        let w = |v: &Vec<Placed>| -> Vec<Focus> {
            v.iter()
                .filter(|w| w.kind() != Kind::WebOnly)
                .map(|w| Focus::Widget(w.wkey()))
                .collect()
        };
        let mut order = vec![Focus::Nav];
        order.extend(w(&p.left_bottom));
        order.extend(w(&p.top));
        if !matches!(self.mode, Mode::Hq) {
            order.push(Focus::Main);
        }
        order.extend(w(&p.footer));
        order.extend(w(&p.right));
        order.extend(
            self.windows
                .iter()
                .filter(|w| w.mode == WinMode::Dock)
                .map(|w| Focus::Window(w.id)),
        );
        order
    }

    fn sync_now(&mut self) {
        if matches!(self.daemon, Daemon::NotRunning) {
            self.connect_daemon();
        }
        // The shown page's own docs too, however fresh (a sync doesn't pull them).
        let docs = self.view_docs();
        if let (Daemon::Running { .. }, Some(a), false) =
            (&self.daemon, self.acct(), docs.is_empty())
        {
            let args = serde_json::json!({ "hub": a.hub, "channel": a.channel, "docs": docs });
            let _ = ipc::call_with(&self.socket, "fetch_docs", args);
        }
        self.notice = Some(match self.daemon {
            Daemon::Running { .. } => match ipc::call(&self.socket, "sync_now") {
                Ok(_) => "Syncing…".into(),
                Err(e) => format!("{e}"),
            },
            Daemon::NotRunning => {
                "No daemon: start `solidified-tui daemon`, or run `solidified-tui sync`.".into()
            }
        });
    }

    /// Enter on a widget row.
    fn act(&mut self, act: Act) -> Result<()> {
        let to_feed = |app: &mut App| -> Result<()> {
            if !matches!(app.mode, Mode::Feed) {
                app.open_module(match app.stream {
                    "direct" => Module::Direct,
                    "channel" => Module::Channel,
                    "pubstream" => Module::Pubstream,
                    _ => Module::Network,
                })?;
            }
            app.list.select(Some(0));
            app.reload()
        };
        match act {
            Act::Notification(n) => self.open_notification(n)?,
            // On the notepad a tag or notebook narrows the notes instead.
            Act::Search(q) if matches!(self.mode, Mode::Notepad { .. }) => {
                self.search = Some(q);
                self.mode = Mode::Notepad { sel: 0 };
                self.focus = Focus::Main;
            }
            Act::Search(q) if matches!(self.mode, Mode::Collection { .. }) => {
                self.search = Some(q);
                if let Mode::Collection { sel, scroll, .. } = &mut self.mode {
                    (*sel, *scroll) = (0, 0);
                }
                self.focus = Focus::Main;
            }
            Act::Search(q) => {
                if !matches!(self.mode, Mode::Feed) {
                    self.open_module(Module::Network)?;
                }
                self.search = Some(q);
                self.list.select(Some(0));
                self.reload()?;
            }
            Act::Filter(f) => {
                if let Some(i) = self.filters.iter().position(|x| *x == f) {
                    self.filters.remove(i);
                } else {
                    self.filters.push(f);
                }
                to_feed(self)?;
            }
            Act::ToggleDirect => self.open_module(if self.stream == "direct" {
                Module::Network
            } else {
                Module::Direct
            })?,
            Act::ClearFilters => {
                self.filters.clear();
                self.open_module(Module::Network)?;
            }
            Act::Room(r) => {
                self.focus = Focus::Main;
                self.open_room(r)?;
            }
            Act::Author(addr, name) => {
                self.author_filter = Some((addr, name.clone()));
                self.open_module(Module::Network)?;
                self.focus = Focus::Main;
                if self.rows.is_empty() {
                    self.notice = Some(format!("No cached posts by {name}."));
                }
            }
            Act::Draft(target) => {
                self.focus = Focus::Main;
                let who = match self.acct().cloned() {
                    Some(a) if recipients::of_slot(&target).is_some() => {
                        recipients::names(&self.store, &a, &target)
                    }
                    Some(a) if !target.is_empty() => self
                        .store
                        .item(&a, &target)?
                        .map(|i| i.author_name)
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                self.compose((!target.is_empty()).then_some((target, who)))?;
            }
            Act::Thread(it) => {
                self.focus = Focus::Main;
                self.open_thread(it)?;
            }
            Act::Compose => {
                self.focus = Focus::Main;
                self.new_post()?;
            }
            Act::Web(url) => {
                self.notice = Some(match open_url(&url) {
                    Ok(()) => format!("Opened {url} (no terminal view for it)"),
                    Err(e) => format!("Couldn't open {url}: {e}"),
                });
            }
            Act::Info => {}
            Act::Pomodoro(key) => self.pomodoro_step(&key),
            Act::Task(task, done) => self.enqueue(Action::TaskDone { task, done })?,
        }
        Ok(())
    }

    /// The view the main column shows (overlays count as the view under them).
    fn module(&self) -> Module {
        match &self.mode {
            Mode::Hq => Module::Hq,
            Mode::Calendar(_) => Module::Calendar,
            Mode::Notepad { .. } => Module::Notepad,
            Mode::Collection {
                coll: collection::Coll::Articles,
                ..
            } => Module::Articles,
            Mode::Collection {
                coll: collection::Coll::Webpages,
                ..
            } => Module::Webpages,
            Mode::Collection { .. } => Module::Cards,
            Mode::Wiki(_) => Module::Wiki,
            Mode::Directory(_) => Module::Directory,
            Mode::Photos(_) => Module::Photos,
            Mode::Jellyfin(_) => Module::Jellyfin,
            Mode::Notifications { .. } => Module::Notifications,
            Mode::Outbox { .. } => Module::Outbox,
            Mode::Chat { .. } | Mode::ChatRoom { .. } => Module::Chat,
            Mode::Connections { .. } => Module::Connections,
            Mode::Files { .. } => Module::Files,
            _ if self.stream == "direct" => Module::Direct,
            _ if self.stream == "channel" => Module::Channel,
            _ if self.stream == "pubstream" => Module::Pubstream,
            _ => Module::Network,
        }
    }

    /// Switches the main column to a view (from the nav or a shortcut key).
    fn open_module(&mut self, m: Module) -> Result<()> {
        if matches!(self.mode, Mode::Chat { .. } | Mode::ChatRoom { .. }) && m != Module::Chat {
            self.chat_watch(false, None);
        }
        match m {
            Module::Network | Module::Direct | Module::Channel | Module::Pubstream => {
                let stream = match m {
                    Module::Direct => "direct",
                    Module::Channel => "channel",
                    Module::Pubstream => "pubstream",
                    _ => "network",
                };
                if self.stream != stream || !matches!(self.mode, Mode::Feed) {
                    self.list.select(Some(0));
                }
                self.stream = stream;
                self.search = None;
                self.mode = Mode::Feed;
                self.reload()?;
            }
            Module::Notifications => {
                if let Some(a) = self.acct().cloned() {
                    let rows = self.store.notifications(&a, NOTIFICATIONS_SHOWN)?;
                    let mut list = ListState::default();
                    list.select((!rows.is_empty()).then_some(0));
                    self.mode = Mode::Notifications { rows, list };
                }
            }
            Module::Outbox => {
                if let Some(a) = self.acct().cloned() {
                    let rows = self.store.outbox_open(&a)?;
                    let mut list = ListState::default();
                    list.select((!rows.is_empty()).then_some(0));
                    self.mode = Mode::Outbox { rows, list };
                }
            }
            Module::Chat => self.open_chat()?,
            Module::Connections => self.open_connections(ConnFilter::All, None)?,
            Module::Files => self.mode = Mode::Files { scroll: 0 },
            Module::Hq => {
                self.mode = Mode::Hq;
                // No view of its own: the first widget takes the keyboard.
                if let Some(f) = self.focus_order().get(1) {
                    self.focus = *f;
                }
            }
            Module::Calendar => {
                if !matches!(self.mode, Mode::Calendar(_)) {
                    self.mode = Mode::Calendar(calendar::Cal::today());
                }
            }
            Module::Notepad => {
                if !matches!(self.mode, Mode::Notepad { .. }) {
                    self.search = None;
                    self.mode = Mode::Notepad { sel: 0 };
                }
            }
            Module::Jellyfin => {
                if !matches!(self.mode, Mode::Jellyfin(_)) {
                    self.mode = Mode::Jellyfin(jellyfin::Jf::new());
                }
                self.jf_want();
            }
            Module::Photos => {
                if !matches!(self.mode, Mode::Photos(_)) {
                    self.mode = Mode::Photos(photos::Photos::new());
                }
            }
            Module::Directory => {
                if !matches!(self.mode, Mode::Directory(_)) {
                    self.mode = Mode::Directory(directory::Dir::new());
                }
            }
            Module::Wiki => {
                if !matches!(self.mode, Mode::Wiki(_)) {
                    self.mode = Mode::Wiki(wiki::Wiki::new());
                }
            }
            Module::Articles | Module::Cards | Module::Webpages => {
                let coll = match m {
                    Module::Articles => collection::Coll::Articles,
                    Module::Cards => collection::Coll::Cards,
                    _ => collection::Coll::Webpages,
                };
                if !matches!(self.mode, Mode::Collection { coll: c, .. } if c == coll) {
                    self.search = None;
                    self.mode = Mode::Collection {
                        coll,
                        sel: 0,
                        scroll: 0,
                    };
                }
            }
        }
        if let Some(a) = self.acct().cloned() {
            self.want_docs(&a);
        }
        Ok(())
    }

    /// Marks a notification read and shows its post if it's cached.
    fn open_notification(&mut self, n: NotificationRow) -> Result<()> {
        if !n.seen {
            self.enqueue(Action::NotifySeen {
                notify_id: n.notify_id,
            })?;
        }
        let post = match self.acct().cloned() {
            Some(a) if !n.b64mid.is_empty() => self.store.item(&a, &n.b64mid)?,
            _ => None,
        };
        match post {
            Some(p) => {
                self.focus = Focus::Main;
                self.open_thread(p)?;
            }
            None if !n.link.is_empty() => {
                self.notice = Some(format!("Not cached: {} (o opens it on the web)", n.link));
            }
            None => {}
        }
        Ok(())
    }

    fn nav_entries(&self) -> Vec<&nav::Entry> {
        self.nav.iter().flat_map(|g| &g.entries).collect()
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
        toast: None,
        socket,
        tx: tx.clone(),
        theme,
        themes_dir,
        color,
        sort: ui.sort.sort(),
        view: ui.view,
        card_top: 0,
        shown: None,
        reveal: false,
        scroll: 0,
        links: Vec::new(),
        cache: HashMap::new(),
        picker: None,
        media_dir,
        images: HashMap::new(),
        thumbs: HashMap::new(),
        photos: HashMap::new(),
        roots,
        author_filter: None,
        stream: "network",
        search: None,
        search_input: None,
        focus: Focus::Main,
        nav: Vec::new(),
        nav_sel: 0,
        layout: None,
        saved: Vec::new(),
        filters: Vec::new(),
        wstate: HashMap::new(),
        pomodoro: HashMap::new(),
        saved_ids: Vec::new(),
        dislike: false,
        windows: Vec::new(),
        next_win: 0,
        post_mode: WinMode::Modal,
        composer_mode: WinMode::Modal,
        popup: None,
        asked: HashMap::new(),
        player: Value::Null,
    };
    app.reload()?;
    app.connect_daemon();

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
        app.sync_toast();
        terminal.draw(|f| draw::draw(f, app))?;
        let msg = match app.tick() {
            Some(t) => match rx.recv_timeout(t) {
                Ok(m) => m,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    app.find_daemon()?;
                    continue; // redraw
                }
                Err(e) => return Err(e.into()),
            },
            None => rx.recv()?,
        };
        match msg {
            Msg::Input(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                app.find_daemon()?;
                if !on_key(app, key)? {
                    return Ok(());
                }
            }
            Msg::Input(Event::Paste(text)) => {
                if let Some(i) = app.active_win()
                    && let WinKind::Compose {
                        title,
                        body,
                        title_focus,
                        ..
                    } = &mut app.windows[i].kind
                {
                    if *title_focus { title } else { body }.insert_str(&text);
                    // A paste is a lot of text at once: keep it safe straight away.
                    app.save_compose_draft(i)?;
                }
            }
            Msg::Input(_) => {} // resize: just redraw
            Msg::Daemon(v) => match v["event"].as_str() {
                Some("changed") => {
                    app.reload()?;
                    if v["resource"] == "jellyfin" {
                        app.jf_want();
                    }
                }
                Some("player") => {
                    app.player = v["data"].clone();
                    app.jf_want();
                }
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
        KeyCode::Char('g') | KeyCode::Home => list.select_first(),
        KeyCode::Char('G') | KeyCode::End => list.select_last(),
        _ => {}
    }
}

/// Returns false to quit.
fn on_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        return Ok(false);
    }
    if app.popup.is_some() {
        app.popup_key(key)?;
        return Ok(true);
    }
    if ctrl && key.code == KeyCode::Up && app.restore_newest() {
        return Ok(true);
    }
    // An opened post or composer: modal and page windows take every key, a
    // docked one only while focused (Tab still moves on from it).
    if let Some(i) = app.active_win() {
        let docked = app.windows[i].mode == WinMode::Dock;
        let tab = matches!(key.code, KeyCode::Tab | KeyCode::BackTab);
        if !(docked && tab && !app.windows[i].typing()) {
            return app.win_key(i, key);
        }
    }
    // Panels: Tab cycles nav → content → widgets, except where Tab is typing.
    let typing = app.search_input.is_some()
        || matches!(app.mode, Mode::Connections { input: Some(_), .. })
        || matches!(&app.mode, Mode::Wiki(v) if v.input.is_some() && app.focus == Focus::Main)
        || matches!(&app.mode, Mode::Directory(d) if d.input.is_some() && app.focus == Focus::Main)
        || matches!(&app.mode, Mode::Photos(p) if p.input.is_some() && app.focus == Focus::Main)
        || matches!(&app.mode, Mode::Jellyfin(j) if j.typing() && app.focus == Focus::Main);
    // E: edit this page's widgets (the web's pencil), from anywhere not typing.
    let chat_line = app.focus == Focus::Main && matches!(app.mode, Mode::ChatRoom { .. });
    // Ctrl+K: the palette (in a line being typed it deletes to the end).
    if !typing && !chat_line && ctrl && key.code == KeyCode::Char('k') {
        app.open_palette();
        return Ok(true);
    }
    if !typing && !chat_line && key.code == KeyCode::Char('E') {
        let mut list = ListState::default();
        list.select(Some(0));
        app.popup = Some(Popup::Layout { list, adding: None });
        return Ok(true);
    }
    if !typing && matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
        let order = app.focus_order();
        let n = order.len();
        let i = order.iter().position(|f| *f == app.focus).unwrap_or(0);
        app.focus = order[if key.code == KeyCode::Tab {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        }];
        if app.focus == Focus::Nav {
            // Start on the current view's entry.
            let m = app.module();
            if let Some(i) = app
                .nav_entries()
                .iter()
                .position(|e| e.target == Target::Module(m))
            {
                app.nav_sel = i;
            }
        }
        return Ok(true);
    }
    if !typing && app.focus == Focus::Nav {
        let n = app.nav_entries().len();
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                app.nav_sel = (app.nav_sel + 1).min(n.saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => app.nav_sel = app.nav_sel.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => app.nav_sel = 0,
            KeyCode::Char('G') | KeyCode::End => app.nav_sel = n.saturating_sub(1),
            KeyCode::Esc => app.focus = Focus::Main,
            KeyCode::Char('q') => return Ok(false),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                match app.nav_entries().get(app.nav_sel).map(|e| e.target.clone()) {
                    Some(Target::Module(m)) => {
                        app.notice = None;
                        app.focus = Focus::Main;
                        app.open_module(m)?;
                    }
                    Some(Target::Web(url)) => {
                        app.notice = Some(match open_url(&url) {
                            Ok(()) => format!("Opened {url} (no terminal view for it)"),
                            Err(e) => format!("Couldn't open {url}: {e}"),
                        });
                    }
                    None => {}
                }
            }
            _ => {}
        }
        return Ok(true);
    }
    if let (false, Focus::Widget(id)) = (typing, app.focus) {
        let Some(placed) = app.page().find(id).cloned() else {
            app.focus = Focus::Main;
            return Ok(true);
        };
        let kind = placed.kind();
        let rows = widgets::rows(app, &placed);
        let st = app.wstate.entry(id).or_default();
        clamp(st, rows.len());
        let sel = st
            .selected()
            .and_then(|i| rows.get(i))
            .map(|r| r.act.clone());
        match key.code {
            KeyCode::Esc if matches!(app.mode, Mode::Hq) => app.focus = Focus::Nav,
            KeyCode::Esc => app.focus = Focus::Main,
            KeyCode::Char('q') => return Ok(false),
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(act) = sel {
                    app.act(act)?;
                }
            }
            KeyCode::Char('d') if kind == Kind::SavedSearches => {
                let label = st
                    .selected()
                    .and_then(|i| rows.get(i))
                    .map(|r| r.label.clone());
                match label.and_then(|l| app.saved_ids.iter().find(|s| s.1 == l).cloned()) {
                    Some((id, label)) => {
                        let mut list = ListState::default();
                        list.select(Some(0));
                        app.popup = Some(Popup::Menu {
                            title: format!("Remove the saved search \u{201c}{label}\u{201d}?"),
                            items: vec![
                                ('n', "Keep it".into(), windows::MenuAct::Nothing),
                                (
                                    'y',
                                    "Remove it (here and on the web)".into(),
                                    windows::MenuAct::DeleteSavedSearch(id),
                                ),
                            ],
                            list,
                        });
                    }
                    None => app.notice = Some("Not saved on the hub yet.".into()),
                }
            }
            KeyCode::Char('a') if kind == Kind::Notifications => {
                app.enqueue(Action::NotifyAllSeen)?;
                app.notice = Some("All marked read.".into());
            }
            KeyCode::Char('n') if kind == Kind::Tasks => app.open_task_form(),
            KeyCode::Char('n') if kind == Kind::Notifications => {
                app.focus = Focus::Main;
                app.open_module(Module::Notifications)?;
            }
            KeyCode::Char('e') => app.open_settings(&placed.key),
            KeyCode::Char('x') if kind == Kind::Pomodoro => {
                app.pomodoro.remove(&placed.key);
            }
            KeyCode::Char('c') => app.compose(None)?,
            KeyCode::Char('s') => app.sync_now(),
            c => list_keys(st, c),
        }
        return Ok(true);
    }
    match &mut app.mode {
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
                    if let Some(n) = sel {
                        app.open_notification(n)?;
                    }
                }
                KeyCode::Char('o') => {
                    if let Some(n) = sel.filter(|n| !n.link.is_empty()) {
                        app.notice = Some(match open_url(&n.link) {
                            Ok(()) => format!("Opened {}", n.link),
                            Err(e) => format!("Couldn't open {}: {e}", n.link),
                        });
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
                KeyCode::Char('f') | KeyCode::Right => {
                    let next = filter.step(1);
                    app.open_connections(next, None)?;
                }
                KeyCode::Left => {
                    let prev = filter.step(-1);
                    app.open_connections(prev, None)?;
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
                        "No daemon: run `solidified-tui files sync --confirm-deletes`.".into()
                    }
                });
            }
            _ => {}
        },
        Mode::Hq => {
            if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                return Ok(false);
            }
        }
        Mode::Calendar(_) => return app.calendar_key(key),
        Mode::Notepad { .. } => return app.notepad_key(key),
        Mode::Collection { .. } => return app.collection_key(key),
        Mode::Wiki(_) => return app.wiki_key(key),
        Mode::Directory(_) => return app.directory_key(key),
        Mode::Photos(_) => return app.photos_key(key),
        Mode::Jellyfin(_) => return app.jellyfin_key(key),
        Mode::Feed => {
            app.notice = None;
            if let Some(ed) = &mut app.search_input {
                match key.code {
                    KeyCode::Esc => app.search_input = None,
                    KeyCode::Enter => {
                        let q = ed.text().trim().to_owned();
                        app.search_input = None;
                        app.search = (!q.is_empty()).then_some(q);
                        app.list.select(Some(0));
                        app.reload()?;
                    }
                    _ => edit_key(ed, key),
                }
                return Ok(true);
            }
            let move_by = |app: &mut App, d: isize| {
                if !app.rows.is_empty() {
                    let max = app.rows.len() as isize - 1;
                    let cur = app.list.selected().unwrap_or(0) as isize;
                    app.list
                        .select(Some((cur.saturating_add(d)).clamp(0, max) as usize));
                }
            };
            match key.code {
                KeyCode::Esc if app.search.is_some() => {
                    app.search = None;
                    app.reload()?;
                }
                KeyCode::Char('/') => {
                    app.search_input = Some(editor::Editor::single_line(
                        app.search.as_deref().unwrap_or(""),
                    ));
                }
                // Save the search (shared with the web's saved searches).
                KeyCode::Char('+') if app.search.is_some() => {
                    let q = app.search.clone().unwrap_or_default();
                    if app.saved.iter().any(|s| s.0 == q) {
                        app.notice = Some(format!("\u{201c}{q}\u{201d} is saved already."));
                    } else {
                        app.enqueue(Action::SavedSearchAdd {
                            label: q.clone(),
                            params: serde_json::json!({ "search": q }).to_string(),
                        })?;
                        app.notice = Some(format!("Saving the search \u{201c}{q}\u{201d}."));
                    }
                }
                KeyCode::Char('H') => app.open_module(if app.stream == "direct" {
                    Module::Network
                } else {
                    Module::Direct
                })?,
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
                KeyCode::Char('.') => {
                    if let Some(it) = app.selected() {
                        app.popup = Some(windows::post_menu(it, false, app.dislike));
                    }
                }
                KeyCode::Char(c @ ('v' | 'L' | 'r' | 'l' | 'd' | 'b' | '1'..='9')) => {
                    if let Some(it) = app.selected().cloned() {
                        app.post_key(c, &it)?;
                    } else if c == 'L' {
                        app.show_links();
                    }
                }
                KeyCode::Char('t') => {
                    let names = builtin_names();
                    let i = names
                        .iter()
                        .position(|n| *n == app.theme.id)
                        .map_or(0, |i| i + 1);
                    let next = names[i % names.len()].clone();
                    app.set_theme(&next);
                }
                KeyCode::Char('R') => app.reload()?,
                KeyCode::Char('A') if app.accounts.len() > 1 => {
                    app.current = (app.current + 1) % app.accounts.len();
                    app.list.select(Some(0));
                    app.reload()?;
                }
                KeyCode::Char('c') => app.new_post()?,
                KeyCode::Char('s') => app.sync_now(),
                KeyCode::Char('o') => {
                    if let Some(a) = app.acct().cloned() {
                        let rows = app.store.outbox_open(&a)?;
                        let mut list = ListState::default();
                        list.select((!rows.is_empty()).then_some(0));
                        app.mode = Mode::Outbox { rows, list };
                    }
                }
                KeyCode::Char('F') => app.mode = Mode::Files { scroll: 0 },
                KeyCode::Char('V') => {
                    app.view = match app.view {
                        FeedView::Cards => FeedView::List,
                        FeedView::List => FeedView::Cards,
                    };
                    app.notice = Some(format!(
                        "{} view ([ui] view = \"{}\" in config.toml to keep it)",
                        if app.view == FeedView::Cards {
                            "Card"
                        } else {
                            "List"
                        },
                        if app.view == FeedView::Cards {
                            "cards"
                        } else {
                            "list"
                        },
                    ));
                }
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
