//! Terminal UI. Reads SQLite and writes the outbox; never touches the network
//! (handoff §2.4). The daemon does the sending and tells us when data changed.

mod bookmarks;
mod calendar;
mod chatrooms;
mod collection;
mod connections;
mod directory;
mod draw;
mod editor;
mod help;
mod jellyfin;
mod keymap;
mod keys_gen;
mod manage;
mod matrix;
mod moderate;
mod nav;
mod netfilter;
mod notepad;
mod pages;
mod palette;
mod photos;
mod post;
mod postopts;
mod recipients;
mod settings;
mod sheet;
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
use solidified_render::{ColorMode, Rendered, Theme};
use solidified_store::{
    Account, Action, ChatMessageRow, ChatRoomRow, ConnectionRow, ItemRow, NotificationRow,
    OutboxKind, OutboxRow, OutboxState, Sort, Store,
};

use crate::config::{FeedView, UiConfig};
use crate::ipc;
use nav::Module;
use widgets::{Act, Kind, Placed, Pomo, WKey};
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
    /// The section list of a module with sections (`tui/sheet.rs`).
    Sections,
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
    /// A page made only of widgets, no view of its own (HQ, Site info).
    Widgets(Module),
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
        /// Who is typing (xchan hashes, from the daemon's live socket).
        typing: Vec<String>,
        /// When we last told the room we type (throttles `chat_typing`).
        typed: Option<Instant>,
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
    Bookmarks(bookmarks::Bm),
    /// The channels page: selected row.
    Manage(usize),
    /// The moderation queue (selected row).
    Moderate(usize),
    /// The hub's user docs.
    Help(help::Help),
    Jellyfin(jellyfin::Jf),
    /// A settings or admin section.
    Sheet(sheet::Sheet),
    /// Messenger's Matrix tab.
    Matrix(matrix::Mx),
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
    /// The section list's selection, and each module's last shown section.
    sec_sel: usize,
    sec_last: HashMap<Module, &'static str>,
    /// Installed hub app URLs (`/spa/nav`), which gate sections.
    installed: Vec<String>,
    /// The shared widget layout (`None`: never customised; defaults apply).
    layout: Option<Value>,
    /// Saved searches: (label, search text).
    saved: Vec<(String, String)>,
    /// Stream filters (Stream Filters widget; `tui/netfilter.rs`).
    net: netfilter::NetFilter,
    /// The feed is filtered here, not by the hub (no answer from it yet).
    net_local: bool,
    /// Selection per widget.
    wstate: HashMap<WKey, ListState>,
    /// Pomodoro timers, by instance key.
    pomodoro: HashMap<String, Pomo>,
    /// Saved searches by id (for saved-search post widgets): (id, label).
    saved_ids: Vec<(i64, String)>,
    /// The hub's `dislike` feature is on: dislike counts are shown.
    dislike: bool,
    /// The channel's features that are on (hub doc `features`).
    features: Vec<String>,
    /// Settings → Privacy allows local-only posts (pconfig `spa`).
    local_only_posts: bool,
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
    /// The daemon's Matrix state (`mx_state`: signed_in, user, error).
    mx: Value,
    /// The Matrix app is on (web Settings → Integrations): Messenger gets its tab.
    matrix_on: bool,
    /// Leader-key bindings (`keybinds.toml`).
    keymap: keymap::Keymap,
    /// Pages left (`history.back`) and gone back from (`history.forward`).
    back_hist: Vec<Module>,
    fwd_hist: Vec<Module>,
    hist_walk: bool,
}

impl App {
    fn acct(&self) -> Option<&Account> {
        self.accounts.get(self.current)
    }

    fn reload(&mut self) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        // Filters go to the hub (`net?<query>` → stream "filtered"); until
        // its answer is here, the cache answers what it can.
        let hub_filtered = self.search.is_none()
            && self.net_doc().is_some_and(|d| {
                self.store
                    .doc(&a, &format!("w:{d}"))
                    .ok()
                    .flatten()
                    .is_some()
            });
        self.net_local = self.net_doc().is_some() && !hub_filtered;
        self.rows = match &self.search {
            Some(q) => self.store.search(&a, q, FEED_WINDOW)?,
            None if hub_filtered => {
                self.store
                    .stream_sorted(&a, "filtered", self.sort, FEED_WINDOW, 0)?
            }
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
        if self.net_local {
            let me = my_address(&a);
            self.rows.retain(|r| self.net.keep(r, &me));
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
        let prefs = self
            .store
            .doc(&a, "spa_prefs")?
            .and_then(|(v, _)| serde_json::from_str::<Value>(&v).ok());
        let overrides = prefs
            .as_ref()
            .map(|p| nav::frontend_overrides(&p["disabled_frontend_modules"]))
            .unwrap_or_default();
        // The keys this user changed on the web, under keybinds.toml.
        let synced = prefs.map(|p| p["keymap"].clone()).filter(|k| !k.is_null());
        if let Some(w) = self.keymap.set_synced(synced)
            && !w.is_empty()
        {
            self.notice = Some(w.join("; "));
        }
        // Default-off frontend module, like Jellyfin (web `modules/matrix/index.ts`).
        self.matrix_on = overrides.iter().any(|o| o == "matrix");
        self.nav = nav::build(doc.as_ref(), &a.hub, &overrides);
        self.installed = nav::installed_apps(doc.as_ref());
        let doc = |k: &str| -> Result<Option<Value>> {
            Ok(self
                .store
                .doc(&a, k)?
                .and_then(|(v, _)| serde_json::from_str::<Value>(&v).ok()))
        };
        self.layout = doc("widget_layout")?;
        self.features = doc("features")?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        self.dislike = self.features.iter().any(|f| f == "dislike");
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
        self.local_only_posts = prefs["local_only_posts"] == "1";
        self.post_mode = WinMode::parse(prefs["post_mode"].as_str().unwrap_or(""));
        self.composer_mode = WinMode::parse(prefs["composer_mode"].as_str().unwrap_or(""));
        for w in &mut self.windows {
            if let WinKind::Thread { entries, sel, .. } = &mut w.kind {
                let top = entries[0].0.uuid.clone();
                if let Some(t) = self.store.item(&a, &top)? {
                    let comments = self.store.thread(&a, &t.mid)?;
                    // Keep the selected entry selected when comments arrive above it.
                    let was = entries[(*sel).min(entries.len() - 1)].0.uuid.clone();
                    *entries = thread_entries(t, comments);
                    *sel = entries
                        .iter()
                        .position(|e| e.0.uuid == was)
                        .unwrap_or((*sel).min(entries.len() - 1));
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
            } => ["webpages".to_owned(), "widget_templates".to_owned()]
                .into_iter()
                .chain(collection::webpage_doc(self, *sel))
                .collect(),
            Mode::Collection { coll, .. } => vec![coll.plural().into()],
            Mode::Wiki(v) => v.docs(self),
            Mode::Directory(d) => vec![d.doc()],
            Mode::Photos(p) => vec![p.doc()],
            Mode::Bookmarks(_) => vec!["bookmarks".into()],
            Mode::Manage(_) => vec!["manage".into()],
            Mode::Connections { .. } => vec!["permcats".into()],
            Mode::Moderate(_) => vec!["moderate".into()],
            Mode::Help(h) => h.docs(self),
            Mode::Jellyfin(_) => vec!["jf_np".into()],
            Mode::Sheet(s) => s.doc().into_iter().collect(),
            Mode::Feed if self.stream == "pubstream" => vec!["pubstream".into()],
            Mode::Feed if matches!(self.stream, "network" | "direct") => {
                let mut v: Vec<String> = ["folders", "stream_langs", "privacy_groups"]
                    .map(String::from)
                    .into();
                if self.stream == "direct" {
                    v.push("dm_recipients".into());
                }
                v.extend(self.net_doc());
                v
            }
            _ => Vec::new(),
        }
    }

    /// The hub doc of the filtered stream, while filters are set on the
    /// network or DM feed.
    fn net_doc(&self) -> Option<String> {
        (matches!(self.mode, Mode::Feed)
            && matches!(self.stream, "network" | "direct")
            && !self.net.is_empty())
        .then(|| format!("net?{}", self.net.query(self.stream == "direct")))
    }

    /// The hub's answer to the current filters is on its way: the daemon is
    /// online and was asked for it lately (a failed fetch sends no event, so
    /// after 30 s it counts as unanswered).
    fn net_loading(&self) -> bool {
        self.net_local
            && matches!(self.daemon, Daemon::Running { online, .. } if online != Some(false))
            && self.net_doc().is_some_and(|d| {
                self.asked
                    .get(&d)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(30))
            })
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
            .chain(matches!(self.popup, Some(windows::Popup::Audience(_))).then(|| "acl".into()))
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
            typing: Vec::new(),
            typed: None,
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
            // A restarted daemon doesn't know the Matrix tab is open.
            if let Mode::Matrix(m) = &self.mode {
                let room = m.room().map(str::to_owned);
                self.mx_watch(Some(room));
            }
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
        self.enqueue_files(action, "")
    }

    /// Queues an action with files to upload with it (`OutboxRow::files`).
    fn enqueue_files(&mut self, action: Action, files: &str) -> Result<()> {
        let Some(a) = self.acct().cloned() else {
            return Ok(());
        };
        self.store.enqueue_files(&a, &action, files)?;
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
            Ok(mut t) => {
                t.body.icons = self.theme.body.icons;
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
        if !self.sections().is_empty() {
            order.push(Focus::Sections);
        }
        order.extend(w(&p.left_bottom));
        order.extend(w(&p.top));
        if !matches!(self.mode, Mode::Widgets(_)) {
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
            Act::NetToggle(k) => {
                self.net.toggle(k);
                to_feed(self)?;
            }
            Act::NetMenu(which) => self.popup = Some(netfilter::menu(self, which)),
            Act::NetRefine => self.open_refine(),
            Act::ToggleDirect => self.open_module(if self.stream == "direct" {
                Module::Network
            } else {
                Module::Direct
            })?,
            Act::ClearFilters => {
                self.net = Default::default();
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
                // A hub draft no composer holds moves into its composer's
                // slot; what the slot held stays a draft of its own.
                let target = match target.strip_prefix("draft:") {
                    Some(_) => {
                        let Some(a) = self.acct().cloned() else {
                            return Ok(());
                        };
                        self.park_composers()?;
                        match self.store.resume_draft(&a, &target)? {
                            Some(slot) => slot,
                            None => {
                                self.notice = Some("Open this draft on the web.".into());
                                return Ok(());
                            }
                        }
                    }
                    None => target,
                };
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
            Act::Go(m) => {
                self.focus = Focus::Main;
                self.open_module(m)?;
            }
            Act::Compose => {
                self.focus = Focus::Main;
                self.new_post()?;
            }
            Act::NewDm => self.open_recipients(),
            Act::Run(m, a) => {
                self.focus = Focus::Main;
                self.open_module(m)?;
                self.page_act(a)?;
            }
            Act::Import => {
                self.popup = Some(Popup::Settings(Box::new(settings::Form::new(
                    settings::Target::Import,
                    serde_json::json!({}),
                ))))
            }
            Act::Upload => {
                self.focus = Focus::Main;
                self.open_module(Module::Files)?;
                self.notice = Some("Put files in a synced folder: the daemon uploads them.".into());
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
            Mode::Widgets(m) => *m,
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
            Mode::Bookmarks(_) => Module::Bookmarks,
            Mode::Manage(_) => Module::Manage,
            Mode::Moderate(_) => Module::Moderate,
            Mode::Help(_) => Module::Help,
            Mode::Jellyfin(_) => Module::Jellyfin,
            Mode::Sheet(s) => s.module,
            Mode::Matrix(_) => Module::Direct,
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
        let from = self.module();
        if from != m && !self.hist_walk {
            self.back_hist.push(from);
            self.fwd_hist.clear();
            if self.back_hist.len() > 50 {
                self.back_hist.remove(0);
            }
        }
        if matches!(self.mode, Mode::Chat { .. } | Mode::ChatRoom { .. }) && m != Module::Chat {
            self.chat_watch(false, None);
        }
        if matches!(self.mode, Mode::Matrix(_)) {
            self.mx_watch(None);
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
            Module::Hq | Module::Siteinfo | Module::Profile | Module::ViewConnections => {
                self.mode = Mode::Widgets(m);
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
            Module::Help => {
                if !matches!(self.mode, Mode::Help(_)) {
                    self.mode = Mode::Help(help::Help::default());
                }
            }
            Module::Addressbook => {
                if !matches!(&self.mode, Mode::Sheet(s) if s.module == m) {
                    self.mode = Mode::Sheet(sheet::Sheet::new(m, "books"));
                }
            }
            Module::Moderate => {
                if !matches!(self.mode, Mode::Moderate(_)) {
                    self.mode = Mode::Moderate(0);
                }
            }
            Module::Manage => {
                if !matches!(self.mode, Mode::Manage(_)) {
                    self.mode = Mode::Manage(0);
                }
            }
            Module::Bookmarks => {
                if !matches!(self.mode, Mode::Bookmarks(_)) {
                    self.mode = Mode::Bookmarks(bookmarks::Bm::default());
                }
            }
            Module::Directory => {
                if !matches!(self.mode, Mode::Directory(_)) {
                    self.mode = Mode::Directory(directory::Dir::new());
                }
            }
            Module::Settings | Module::Admin => {
                if !matches!(&self.mode, Mode::Sheet(s) if s.module == m) {
                    self.open_sections(m)?;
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
/// `solidified-tui keys [--check]`.
pub fn keys(check: bool) -> Result<()> {
    let (k, warn) = keymap::Keymap::load(crate::config::path().as_deref());
    for w in &warn {
        eprintln!("{w}");
    }
    if check {
        anyhow::ensure!(warn.is_empty(), "keybinds.toml has problems (above)");
        eprintln!("keybinds.toml is fine.");
    } else {
        print!("{}", k.dump());
    }
    Ok(())
}

/// What's wrong with `keybinds.toml` (nothing: fine or absent).
pub fn key_problems() -> Vec<String> {
    keymap::Keymap::load(crate::config::path().as_deref()).1
}

pub(crate) fn open_url(url: &str) -> Result<()> {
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
    let mut theme =
        Theme::load(&ui.theme, themes_dir.as_deref(), color).map_err(anyhow::Error::msg)?;
    theme.body.icons = ui.icons.icons();
    let (keymap, kb_warn) = keymap::Keymap::load(crate::config::path().as_deref());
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
        sec_sel: 0,
        sec_last: HashMap::new(),
        installed: Vec::new(),
        layout: None,
        saved: Vec::new(),
        net: Default::default(),
        net_local: false,
        wstate: HashMap::new(),
        pomodoro: HashMap::new(),
        saved_ids: Vec::new(),
        dislike: false,
        features: Vec::new(),
        local_only_posts: false,
        windows: Vec::new(),
        next_win: 0,
        post_mode: WinMode::Modal,
        composer_mode: WinMode::Modal,
        popup: None,
        asked: HashMap::new(),
        player: Value::Null,
        mx: Value::Null,
        matrix_on: false,
        keymap,
        back_hist: Vec::new(),
        fwd_hist: Vec::new(),
        hist_walk: false,
    };
    app.reload()?;
    app.connect_daemon();
    if !kb_warn.is_empty() {
        app.notice = Some(kb_warn.join("; "));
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
                    if v["resource"] == "accounts" {
                        app.accounts_changed(&v)?;
                    }
                    app.reload()?;
                    if v["resource"] == "jellyfin" {
                        app.jf_want();
                    }
                    if v["resource"] == "matrix" && matches!(app.mode, Mode::Matrix(_)) {
                        app.mx = ipc::call(&app.socket, "mx_state").unwrap_or_default();
                    }
                }
                Some("imported") => match (v["error"].as_str(), v["uuid"].as_str()) {
                    (Some(e), _) => app.notice = Some(e.to_owned()),
                    (None, Some(uuid)) => {
                        let it = app
                            .acct()
                            .filter(|a| {
                                v["hub"] == a.hub.as_str() && v["channel"] == a.channel.as_str()
                            })
                            .cloned()
                            .and_then(|a| app.store.item(&a, uuid).ok().flatten());
                        match it {
                            Some(it) => {
                                app.focus = Focus::Main;
                                app.open_thread(it)?;
                            }
                            None => {
                                app.notice = Some("Imported; it's in the other account.".into())
                            }
                        }
                    }
                    _ => {}
                },
                Some("typing") => {
                    if let Mode::ChatRoom { room, typing, .. } = &mut app.mode
                        && v["room"].as_i64() == Some(room.id)
                    {
                        *typing = v["hashes"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|h| h.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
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

/// List movement on a `ListState`; false: not a movement.
fn list_act(list: &mut ListState, a: &str) -> bool {
    let cur = list.selected().unwrap_or(0);
    match a {
        "list.next" => list.select_next(),
        "list.prev" => list.select_previous(),
        "list.top" => list.select_first(),
        "list.bottom" => list.select_last(),
        "list.page_down" => list.select(Some(cur.saturating_add(10))),
        "list.page_up" => list.select(Some(cur.saturating_sub(10))),
        _ => return false,
    }
    true
}

/// List movement on an index into `0..=last`; false: not a movement.
fn sel_act(sel: &mut usize, last: usize, a: &str) -> bool {
    *sel = match a {
        "list.next" => (*sel + 1).min(last),
        "list.prev" => sel.saturating_sub(1),
        "list.top" => 0,
        "list.bottom" => last,
        "list.page_down" => (*sel + 10).min(last),
        "list.page_up" => sel.saturating_sub(10),
        _ => return false,
    };
    true
}

/// Returns false to quit.
fn on_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    if let Some(w) = app.keymap.reload_if_changed() {
        app.notice = Some(if w.is_empty() {
            "keybinds.toml reloaded.".into()
        } else {
            w.join("; ")
        });
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Ok(false);
    }
    match &app.popup {
        Some(Popup::Leader(..)) => return app.leader_key(key),
        Some(Popup::Help { .. }) => {
            app.help_key(key);
            return Ok(true);
        }
        Some(_) => {
            app.popup_key(key)?;
            return Ok(true);
        }
        None => {}
    }
    let stack = app.contexts();
    let typing = stack[0].is_text();
    // The leader, from any page or window; a plain one not while typing.
    if app.keymap.is_leader(&key) && (app.keymap.leader_chord() || !typing) {
        app.popup = Some(Popup::Leader(String::new(), false));
        return Ok(true);
    }
    // Matrix's image viewer and reaction picker take any key.
    if app.active_win().is_none()
        && app.focus == Focus::Main
        && matches!(&app.mode, Mode::Matrix(m) if m.modal())
    {
        return app.matrix_key(key);
    }
    match app.keymap.resolve(&stack, &key) {
        Some(a) => app.dispatch(a),
        None if typing => {
            app.type_key(key)?;
            Ok(true)
        }
        // "g n", "u t": the shared map's sequences, without the leader.
        None => {
            if let Some(c) = app.keymap.starts_seq(&key) {
                app.popup = Some(Popup::Leader(c.to_string(), true));
            }
            Ok(true)
        }
    }
}

impl App {
    /// Runs an action: the focused window, widget or page first, then the
    /// global ones. Returns false to quit.
    pub(super) fn dispatch(&mut self, a: &'static str) -> Result<bool> {
        let done = if let Some(i) = self.active_win() {
            self.win_act(i, a)?
        } else {
            match self.focus {
                Focus::Nav => self.nav_act(a)?,
                Focus::Sections => self.sections_act(a)?,
                Focus::Widget(id) => self.widget_act(id, a)?,
                Focus::Main | Focus::Window(_) => self.page_act(a)?,
            }
        };
        if done { Ok(true) } else { self.global_act(a) }
    }

    /// A plain key for the text field that has the keys.
    fn type_key(&mut self, key: KeyEvent) -> Result<()> {
        if let Some(i) = self.active_win() {
            return self.compose_type(i, key);
        }
        let ed = match &mut self.mode {
            _ if self.search_input.is_some() => self.search_input.as_mut(),
            Mode::Connections { input, .. } => input.as_mut(),
            Mode::ChatRoom { input, .. } => Some(input),
            Mode::Wiki(v) => v.input.as_mut(),
            Mode::Directory(d) => d.input.as_mut(),
            Mode::Photos(p) => p.input.as_mut().map(|i| &mut i.1),
            Mode::Bookmarks(b) => b.input.as_mut().map(|i| &mut i.1),
            Mode::Jellyfin(j) => j.input_mut(),
            Mode::Matrix(m) => Some(m.input_mut()),
            _ => None,
        };
        if let Some(ed) = ed {
            edit_key(ed, key);
        }
        // Live layer: tell the room we type, at most every 3 s (the web's pace).
        if let Mode::ChatRoom { input, typed, .. } = &mut self.mode
            && !input.is_blank()
            && typed.is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
            && matches!(self.daemon, Daemon::Running { .. })
        {
            *typed = Some(Instant::now());
            let _ = ipc::call_with(
                &self.socket,
                "chat_typing",
                serde_json::json!({"typing": true}),
            );
        }
        Ok(())
    }

    fn nav_act(&mut self, a: &str) -> Result<bool> {
        let last = self.nav_entries().len().saturating_sub(1);
        match a {
            "back" => self.focus = Focus::Main,
            "list.open" => {
                if let Some(t) = self
                    .nav_entries()
                    .get(self.nav_sel)
                    .map(|e| e.target.clone())
                {
                    self.open_target(t)?;
                }
            }
            _ => return Ok(sel_act(&mut self.nav_sel, last, a)),
        }
        Ok(true)
    }

    fn widget_act(&mut self, id: WKey, a: &str) -> Result<bool> {
        let Some(placed) = self.page().find(id).cloned() else {
            self.focus = Focus::Main;
            return Ok(true);
        };
        let kind = placed.kind();
        let rows = widgets::rows(self, &placed);
        let st = self.wstate.entry(id).or_default();
        clamp(st, rows.len());
        let sel = st.selected().and_then(|i| rows.get(i));
        let (act, label) = (sel.map(|r| r.act.clone()), sel.map(|r| r.label.clone()));
        match a {
            "back" if matches!(self.mode, Mode::Widgets(_)) => self.focus = Focus::Nav,
            "back" => self.focus = Focus::Main,
            "list.open" => {
                if let Some(act) = act {
                    self.act(act)?;
                }
            }
            "item.delete" if kind == Kind::SavedSearches => {
                match label.and_then(|l| self.saved_ids.iter().find(|s| s.1 == l).cloned()) {
                    Some((id, label)) => {
                        let mut list = ListState::default();
                        list.select(Some(0));
                        self.popup = Some(Popup::Menu {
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
                    None => self.notice = Some("Not saved on the hub yet.".into()),
                }
            }
            "notifications.read_all" if kind == Kind::Notifications => {
                self.enqueue(Action::NotifyAllSeen)?;
                self.notice = Some("All marked read.".into());
            }
            "page.primary" if kind == Kind::Tasks => self.open_task_form(),
            "widget.settings" => self.open_settings(&placed.key),
            "widget.reset" if kind == Kind::Pomodoro => {
                self.pomodoro.remove(&placed.key);
            }
            _ => return Ok(list_act(st, a)),
        }
        Ok(true)
    }

    /// An action for the page's own view; false: not one of its own.
    fn page_act(&mut self, a: &str) -> Result<bool> {
        match &mut self.mode {
            Mode::Outbox { rows, list } => {
                let sel = list.selected().and_then(|i| rows.get(i)).cloned();
                match a {
                    "back" => self.mode = Mode::Feed,
                    "list.open" | "outbox.retry" => {
                        if let Some(r) = sel.filter(|r| r.state == OutboxState::Failed) {
                            self.store.retry(r.id)?;
                            self.reload()?;
                            self.kick();
                        }
                    }
                    "outbox.discard" => {
                        if let (Some(r), Some(acct)) = (sel, self.acct().cloned()) {
                            self.notice = Some(if !self.store.discard(&acct, r.id)? {
                                "Can't discard: it may already be on the hub.".into()
                            } else if matches!(r.kind, OutboxKind::Post | OutboxKind::Comment) {
                                // Only typed text goes to drafts (Store::discard).
                                "Discarded; the text is kept in your drafts.".into()
                            } else {
                                "Discarded.".into()
                            });
                            self.reload()?;
                        }
                    }
                    _ => return Ok(list_act(list, a)),
                }
            }
            Mode::Notifications { rows, list } => {
                let sel = list.selected().and_then(|i| rows.get(i)).cloned();
                match a {
                    "back" => self.mode = Mode::Feed,
                    "notifications.read_all" => {
                        self.enqueue(Action::NotifyAllSeen)?;
                        self.notice = Some("All marked read.".into());
                    }
                    "list.open" => {
                        if let Some(n) = sel {
                            self.open_notification(n)?;
                        }
                    }
                    "notifications.web" => {
                        if let Some(n) = sel.filter(|n| !n.link.is_empty()) {
                            self.notice = Some(match open_url(&n.link) {
                                Ok(()) => format!("Opened {}", n.link),
                                Err(e) => format!("Couldn't open {}: {e}", n.link),
                            });
                        }
                    }
                    _ => return Ok(list_act(list, a)),
                }
            }
            Mode::Chat { rooms, list } => match a {
                "back" => {
                    self.mode = Mode::Feed;
                    self.chat_watch(false, None);
                }
                "page.primary" | "item.edit" | "item.delete" => {
                    let sel = list.selected().and_then(|i| rooms.get(i)).cloned();
                    if let Some(p) = self
                        .acct()
                        .and_then(|acc| chatrooms::room_act(&acc.channel, a, sel.as_ref()))
                    {
                        self.sheet_run(p)?;
                    }
                }
                "list.open" => {
                    if let Some(r) = list.selected().and_then(|i| rooms.get(i)).cloned() {
                        self.open_room(r)?;
                    }
                }
                _ => return Ok(list_act(list, a)),
            },
            Mode::ChatRoom {
                room,
                input,
                scroll,
                typed,
                ..
            } => match a {
                "back" => self.open_chat()?,
                "chat.older" => *scroll += 10,
                "chat.newer" => *scroll = scroll.saturating_sub(10),
                "chat.newline" => input.insert_char('\n'),
                "chat.send" => {
                    if !input.is_blank() {
                        let action = Action::Chat {
                            room: room.id,
                            body: input.text(),
                        };
                        *input = editor::Editor::new("");
                        *scroll = 0;
                        if typed.take().is_some() {
                            let args = serde_json::json!({"typing": false});
                            let _ = ipc::call_with(&self.socket, "chat_typing", args);
                        }
                        self.enqueue(action)?;
                    }
                }
                _ => return Ok(false),
            },
            Mode::Connections {
                rows,
                list,
                filter,
                input,
            } => {
                if let Some(ed) = input {
                    match a {
                        "back" => *input = None,
                        "line.submit" => {
                            let address = ed.text().trim().to_owned();
                            if address.is_empty() {
                                *input = None;
                            } else {
                                let f = *filter;
                                self.enqueue(Action::Connect {
                                    address: address.clone(),
                                })?;
                                self.open_connections(f, None)?;
                                self.notice =
                                    Some(format!("Connection request to {address} queued."));
                            }
                        }
                        _ => return Ok(false),
                    }
                    return Ok(true);
                }
                let sel = list.selected().and_then(|i| rows.get(i)).cloned();
                match a {
                    // To the directory's section list.
                    "back" => return Ok(false),
                    "page.tab_next" | "page.tab_prev" => {
                        let next = filter.step(if a == "page.tab_next" { 1 } else { -1 });
                        self.open_connections(next, None)?;
                    }
                    "page.primary" => *input = Some(editor::Editor::single_line("")),
                    "item.menu" => {
                        if let Some(c) = &sel {
                            self.popup = Some(connections::menu_for(c));
                        }
                    }
                    "connections.approve" => match sel {
                        Some(c) if c.pending => {
                            let f = *filter;
                            self.enqueue(Action::Approve { id: c.id })?;
                            self.open_connections(f, None)?;
                            self.notice = Some(format!("Approving {}.", c.name));
                        }
                        Some(c) => {
                            self.notice = Some(format!("{} isn't waiting for approval.", c.name))
                        }
                        None => {}
                    },
                    "list.open" => {
                        if let Some(c) = sel {
                            self.author_filter = Some((c.address.clone(), c.name.clone()));
                            self.mode = Mode::Feed;
                            self.list.select(Some(0));
                            self.reload()?;
                            if self.rows.is_empty() {
                                self.notice = Some(format!("No cached posts by {}.", c.name));
                            }
                        }
                    }
                    _ => return Ok(list_act(list, a)),
                }
            }
            Mode::Files { scroll } => match a {
                "back" => self.mode = Mode::Feed,
                "list.next" => *scroll = scroll.saturating_add(1),
                "list.prev" => *scroll = scroll.saturating_sub(1),
                "list.page_down" => *scroll = scroll.saturating_add(10),
                "list.page_up" => *scroll = scroll.saturating_sub(10),
                "files.confirm" => {
                    self.notice = Some(match self.daemon {
                        Daemon::Running { .. } => {
                            match ipc::call(&self.socket, "confirm_deletes") {
                                Ok(_) => "Held deletes confirmed; the daemon runs them now.".into(),
                                Err(e) => format!("{e}"),
                            }
                        }
                        Daemon::NotRunning => {
                            "No daemon: run `solidified-tui files sync --confirm-deletes`.".into()
                        }
                    });
                }
                _ => return Ok(false),
            },
            Mode::Widgets(_) => return Ok(false),
            Mode::Calendar(_) => return self.calendar_act(a),
            Mode::Notepad { .. } => return self.notepad_act(a),
            Mode::Collection { .. } => return self.collection_act(a),
            Mode::Wiki(_) => return self.wiki_act(a),
            Mode::Directory(_) => return self.directory_act(a),
            Mode::Photos(_) => return self.photos_act(a),
            Mode::Bookmarks(_) => return self.bookmarks_act(a),
            Mode::Manage(_) => return self.manage_act(a),
            Mode::Moderate(_) => return self.moderate_act(a),
            Mode::Help(_) => return self.help_act(a),
            Mode::Jellyfin(_) => return self.jellyfin_act(a),
            Mode::Sheet(_) => return self.sheet_act(a),
            Mode::Matrix(_) => return self.matrix_act(a),
            Mode::Feed => return self.feed_act(a),
        }
        Ok(true)
    }

    fn feed_act(&mut self, a: &str) -> Result<bool> {
        self.notice = None;
        if let Some(ed) = &mut self.search_input {
            match a {
                "back" => self.search_input = None,
                "line.submit" => {
                    let q = ed.text().trim().to_owned();
                    self.search_input = None;
                    self.search = (!q.is_empty()).then_some(q);
                    self.list.select(Some(0));
                    self.reload()?;
                }
                _ => return Ok(false),
            }
            return Ok(true);
        }
        let n = self.rows.len().saturating_sub(1);
        let mut sel = self.list.selected().unwrap_or(0);
        if sel_act(&mut sel, n, a) {
            if !self.rows.is_empty() {
                self.list.select(Some(sel));
            }
            return Ok(true);
        }
        match a {
            "back" if self.search.is_some() => {
                self.search = None;
                self.reload()?;
            }
            "back" if self.author_filter.is_some() => {
                self.author_filter = None;
                self.reload()?;
            }
            "page.search" => {
                self.search_input = Some(editor::Editor::single_line(
                    self.search.as_deref().unwrap_or(""),
                ));
            }
            // Save the search (shared with the web's saved searches).
            "feed.save_search" if self.search.is_some() => {
                let q = self.search.clone().unwrap_or_default();
                if self.saved.iter().any(|s| s.0 == q) {
                    self.notice = Some(format!("\u{201c}{q}\u{201d} is saved already."));
                } else {
                    self.enqueue(Action::SavedSearchAdd {
                        label: q.clone(),
                        params: serde_json::json!({ "search": q }).to_string(),
                    })?;
                    self.notice = Some(format!("Saving the search \u{201c}{q}\u{201d}."));
                }
            }
            // Messenger's header switcher: Direct messages → Matrix.
            "page.tab_next"
                if self.stream == "direct" && self.matrix_on && self.search.is_none() =>
            {
                self.open_matrix()
            }
            // Scroll the post; draw() clamps to its length.
            "reader.down" => self.scroll = self.scroll.saturating_add(3),
            "reader.up" => self.scroll = self.scroll.saturating_sub(3),
            "post.menu" => {
                if let Some(it) = self.selected() {
                    self.popup = Some(windows::post_menu(it, false, self.dislike));
                }
            }
            "list.open" => {
                if let Some(it) = self.selected().cloned() {
                    self.open_thread(it)?;
                }
            }
            _ if a.starts_with("post.") => match self.selected().cloned() {
                Some(it) => return self.post_act(a, &it),
                None if a == "post.links" => self.show_links(),
                None => {}
            },
            _ => return Ok(false),
        }
        Ok(true)
    }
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
