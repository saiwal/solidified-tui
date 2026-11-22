//! Terminal UI. Reads SQLite and writes the outbox; never touches the network
//! (handoff §2.4). The daemon does the sending and tells us when data changed.

mod draw;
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
    Account, Action, ItemRow, NotificationRow, OutboxKind, OutboxRow, OutboxState, Store,
};

use crate::config::{FrameKind, UiConfig};
use crate::ipc;

/// ponytail: the feed loads one fixed window; paging on scroll comes with the real Feed view.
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
    Links {
        links: Vec<String>,
        list: ListState,
    },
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
    };
    app.reload()?;
    app.connect_daemon();
    if app.frame == FrameKind::Lcars {
        app.start_tick();
    }

    let mut terminal = ratatui::init();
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
                KeyCode::Char('c') => {
                    if let Some(a) = app.acct().cloned() {
                        app.mode = Mode::Compose {
                            target: None,
                            text: app.store.draft(&a, "")?.unwrap_or_default(),
                        };
                    }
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
