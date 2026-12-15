//! `solidified-tui daemon`: sync and outbox in the background (ARCHITECTURE §7).
//!
//! One current-thread runtime and one loop. It sleeps until the earliest of: the
//! next pull, the next due outbox row, an IPC request, or a shutdown signal.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use solidified_api::{ApiError, Client, Cookies, Notification, SessionAuth};
use solidified_store::{Account, OutboxKind, Store, notify_key, outbox_failed_key};
use solidified_sync::live::{LiveCmd, LiveEvent};
use solidified_sync::{
    PollingTransport, SyncError, Transport, flush_outbox, store_notifications, sync_account,
};
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

use crate::config::{self, NotifyConfig};
use crate::notify::{self, Alert};
use crate::secrets::{self, Kind};

/// What a transport task hands the main loop.
type NotifyMsg = (Account, Result<Vec<Notification>, String>);

/// Pull interval while a TUI is subscribed / while nobody is watching (SYNC-DESIGN A1).
const PULL_WATCHED: Duration = Duration::from_secs(60);
const PULL_IDLE: Duration = Duration::from_secs(600);
/// Offline probe backoff bounds (SYNC-DESIGN A5).
const PROBE_MIN: Duration = Duration::from_secs(5);
const PROBE_MAX: Duration = Duration::from_secs(300);

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// The single-instance lock for a data dir (ARCHITECTURE §1). `None` when another
/// process (a daemon, or a one-shot `sync`/`post`) holds it. Released on drop.
pub fn try_lock(data_dir: &Path) -> Result<Option<File>> {
    let f = File::create(data_dir.join("daemon.lock")).context("cannot create the lock file")?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).context("cannot lock the data directory"),
    }
}

/// A logged-in account with its API client. Built from the keyring, so call it
/// outside async code (see `secrets`).
pub struct Session {
    pub acct: Account,
    pub client: Arc<Client<SessionAuth>>,
    saved: Cookies,
    /// The account's notification transport task (daemon only).
    transport: Option<tokio::task::JoinHandle<()>>,
    /// The account's live socket task and its commands (daemon only).
    live: Option<(UnboundedSender<LiveCmd>, tokio::task::JoinHandle<()>)>,
}

impl Session {
    /// Tells the account's live socket something (no-op without one).
    fn live(&self, cmd: LiveCmd) {
        if let Some((tx, _)) = &self.live {
            let _ = tx.send(cmd);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(t) = &self.transport {
            t.abort();
        }
        if let Some((_, t)) = &self.live {
            t.abort();
        }
    }
}

impl Session {
    /// `None` when the account has no stored session or password (logged out).
    pub fn load(acct: &Account, http: &solidified_api::HttpClient) -> Result<Option<Self>> {
        let session = secrets::load(acct, Kind::Session)?;
        let password = secrets::load(acct, Kind::Password)?;
        if session.is_none() && password.is_none() {
            return Ok(None);
        }
        let hub = solidified_api::Hub::parse(&acct.hub)?;
        let creds = password.map(|password| solidified_api::Credentials {
            username: acct.channel.clone(),
            password,
        });
        let saved = Cookies::parse(session.as_deref().unwrap_or(""));
        let auth = SessionAuth::new(http.clone(), hub.clone(), saved.clone(), creds);
        Ok(Some(Self {
            acct: acct.clone(),
            client: Arc::new(Client::new(http.clone(), hub, auth)),
            saved,
            transport: None,
            live: None,
        }))
    }

    /// The session cookie to persist, if a re-login changed it.
    pub fn changed_session(&mut self) -> Option<String> {
        let now = self.client.auth().session();
        if now == self.saved || now.is_empty() {
            return None;
        }
        self.saved = now.clone();
        Some(now.to_string())
    }
}

enum Cmd {
    SyncNow,
    Flush,
    /// Sync now, and let held deletes run (SYNC-DESIGN B8).
    ConfirmDeletes,
    /// Refresh one thread's comments now (the TUI opened it).
    FetchThread(String),
    /// Fetch widget documents the TUI is showing (`solidified_sync::widget_doc_path`).
    FetchDocs(Account, Vec<String>),
    /// The TUI's chat view: refresh the account's rooms and poll `room` (if
    /// any) while it stays open. `None`: chat closed.
    ChatWatch(Option<(Account, Option<i64>)>),
    /// We are typing in the open room (false: stopped).
    ChatTyping(bool),
    /// Sign another channel of `from`'s hub account in as its own account
    /// (the TUI's channels page).
    AddChannel(Account, String),
    /// Import a post from another hub by its URL (`GET /spa/search?url=`),
    /// pull its thread, and tell the TUI (`imported` event).
    ImportPost(Account, String),
}

/// Message poll interval while a chat room is open in the TUI.
const CHAT_POLL: Duration = Duration::from_secs(5);
/// The open room's safety poll while the live socket watches it.
const CHAT_POLL_LIVE: Duration = Duration::from_secs(60);

pub fn run(data_dir: &Path) -> Result<()> {
    // Validate the config before anything else, so a typo fails before "running".
    let full = config::load(config::path().as_deref())?;
    let cfg = full.notifications;
    // Images are prefetched only when the TUI will show them.
    let media_dir = full.ui.images.then(|| crate::media::dir(data_dir));
    let files_cfg = full.files;
    let Some(_lock) = try_lock(data_dir)? else {
        bail!(
            "another solidified-tui daemon (or a running `solidified-tui sync`) already uses {}",
            data_dir.display()
        );
    };
    let log = data_dir.join("daemon.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("cannot open {}", log.display()))?;
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .init();
    eprintln!("solidified-tui daemon running; log: {}", log.display());

    let store = Store::open(&data_dir.join("solidified-tui.db"))?;
    let recovered = store.recover_interrupted()?;
    if recovered > 0 {
        info!(recovered, "outbox rows interrupted by a previous crash");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let socket = crate::ipc::socket_path(data_dir);
    let result = runtime.block_on(serve(store, &socket, cfg, media_dir, files_cfg, data_dir));
    let _ = std::fs::remove_file(&socket);
    info!("daemon stopped");
    result
}

#[cfg(not(unix))]
async fn serve(
    _: Store,
    _: &Path,
    _: NotifyConfig,
    _: Option<std::path::PathBuf>,
    _: Vec<crate::config::FilesConfig>,
    _: &Path,
) -> Result<()> {
    bail!("the daemon is not supported on this platform yet")
}

#[cfg(unix)]
async fn serve(
    mut store: Store,
    socket: &Path,
    cfg: NotifyConfig,
    media_dir: Option<std::path::PathBuf>,
    files_cfg: Vec<crate::config::FilesConfig>,
    data_dir: &Path,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::signal::unix::{SignalKind, signal};
    use tokio::sync::{broadcast, mpsc, watch};

    // We hold the lock, so a leftover socket file is stale.
    let _ = std::fs::remove_file(socket);
    let listener = tokio::net::UnixListener::bind(socket)
        .with_context(|| format!("cannot listen on {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    info!(socket = %socket.display(), "listening");

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let (events, _) = broadcast::channel::<String>(64);
    let (status_tx, status_rx) =
        watch::channel(json!({"online": null, "last_sync": null, "error": null}));
    // The Jellyfin player (crate::player): its own task, fed over IPC.
    let (ptx, prx) = mpsc::unbounded_channel::<crate::player::PCmd>();
    let (pstate_tx, pstate_rx) = watch::channel(Value::Null);
    let (clients_tx, clients_rx) = watch::channel(Vec::new());
    // Matrix (crate::matrix): its own task, which runs the SDK worker on demand.
    let (mtx, mrx) = mpsc::unbounded_channel::<crate::matrix::MCmd>();
    let (mstate_tx, mstate_rx) = watch::channel(Value::Null);
    tokio::spawn(crate::matrix::run(
        data_dir.to_owned(),
        mrx,
        events.clone(),
        mstate_tx,
        cfg.clone(),
    ));
    // Desktop media keys / player widgets (MPRIS).
    #[cfg(all(unix, not(target_os = "macos")))]
    tokio::spawn(crate::mpris::serve(
        ptx.clone(),
        pstate_rx.clone(),
        media_dir.clone(),
    ));
    tokio::spawn(crate::player::run(
        data_dir.join("solidified-tui.db"),
        media_dir.clone(),
        socket.with_extension("mpv"),
        prx,
        events.clone(),
        pstate_tx,
        clients_rx,
    ));
    tokio::spawn(accept_loop(
        listener,
        cmd_tx,
        events.clone(),
        status_rx,
        Player {
            tx: ptx,
            state: pstate_rx,
        },
        Matrix {
            tx: mtx,
            state: mstate_rx,
        },
    ));

    let mut sigterm = signal(SignalKind::terminate())?;
    let http = solidified_api::http_client()?;
    let (ntx, mut nrx) = mpsc::unbounded_channel::<NotifyMsg>();
    let (ltx, mut lrx) = mpsc::unbounded_channel::<(Account, LiveEvent)>();
    // The live socket watches the open room: its events say when to fetch.
    let mut chat_live = false;
    let watched = Arc::new(AtomicBool::new(false));
    let mut desktop_broken = false;
    let mut confirm_deletes = false;
    // A manual sync also refreshes the hub docs (nav, layout, window modes),
    // so a change made on the web shows without waiting `HUB_DOCS_EVERY`.
    let mut force_nav = false;
    let mut fetch_thread: Option<String> = None;
    let mut fetch_docs: Option<(Account, Vec<String>)> = None;
    // The chat view's account and open room; `chat_refresh`: rooms list wanted.
    let mut chat: Option<(Account, Option<i64>)> = None;
    let mut chat_refresh = false;
    let mut next_chat = Instant::now();
    let mut sessions: Vec<Session> = Vec::new();
    let mut next_pull = Instant::now();
    let mut probe = PROBE_MIN;
    let mut status = json!({"online": null, "last_sync": null, "error": null});

    loop {
        // Sleep until the next pull or the next due outbox row, whichever is first.
        let now = unix_now();
        let flush_at = sessions
            .iter()
            .filter_map(|s| store.next_due(&s.acct).ok().flatten())
            .min()
            .map(|t| Instant::now() + Duration::from_secs(t.saturating_sub(now).max(0) as u64));
        let mut wake = flush_at.map_or(next_pull, |f| f.min(next_pull));
        watched.store(events.receiver_count() > 0, Ordering::Relaxed);
        // The TUI quit without closing chat: stop polling and leave the room.
        if events.receiver_count() == 0
            && let Some((acct, Some(room))) = chat.take()
            && let Some(s) = sessions.iter().find(|s| s.acct == acct)
        {
            s.live(LiveCmd::Room(None));
            let _ = s.client.chat_presence(&acct.channel, room, false).await;
        }
        if matches!(chat, Some((_, Some(_)))) || chat_refresh {
            wake = wake.min(next_chat);
        }
        tokio::select! {
            _ = tokio::time::sleep_until(wake.into()) => {}
            cmd = cmd_rx.recv() => match cmd {
                Some(Cmd::SyncNow) => {
                    force_nav = true;
                    next_pull = Instant::now();
                }
                Some(Cmd::ConfirmDeletes) => {
                    confirm_deletes = true;
                    next_pull = Instant::now();
                }
                Some(Cmd::FetchThread(uuid)) => fetch_thread = Some(uuid),
                Some(Cmd::FetchDocs(acct, docs)) => fetch_docs = Some((acct, docs)),
                Some(Cmd::AddChannel(from, nick)) => {
                    let ev = match add_channel(&store, &http, &from, &nick).await {
                        Ok(()) => {
                            info!(account = %nick, hub = %from.hub, "channel signed in");
                            next_pull = Instant::now();
                            json!({"v": 1, "event": "changed", "resource": "accounts",
                                   "hub": from.hub, "added": nick})
                        }
                        Err(e) => {
                            warn!(account = %nick, "sign in: {e:#}");
                            json!({"v": 1, "event": "changed", "resource": "accounts",
                                   "error": format!("Couldn't sign {nick} in: {e:#}")})
                        }
                    };
                    let _ = events.send(ev.to_string());
                }
                Some(Cmd::ImportPost(acct, url)) => {
                    let ev = match sessions.iter().find(|s| s.acct == acct) {
                        None => json!({"v": 1, "event": "imported", "error": "That account isn't signed in."}),
                        Some(s) => match s.client.import_url(&url).await {
                            Ok(uuid) => {
                                if let Err(e) = solidified_sync::pull_any_thread(
                                    &s.client, &mut store, &acct, &uuid, None,
                                )
                                .await
                                {
                                    warn!(account = %acct.channel, "import: thread: {e}");
                                }
                                json!({"v": 1, "event": "imported", "hub": acct.hub,
                                       "channel": acct.channel, "uuid": uuid})
                            }
                            Err(e) => {
                                warn!(account = %acct.channel, "import: {e}");
                                json!({"v": 1, "event": "imported", "error": format!("Couldn't import: {e}")})
                            }
                        },
                    };
                    let _ = events.send(ev.to_string());
                }
                Some(Cmd::ChatWatch(w)) => {
                    // Leaving a room (closed, or switched): tell the hub.
                    if let Some((acct, Some(room))) = &chat
                        && w.as_ref().is_none_or(|(a, r)| a != acct || *r != Some(*room))
                        && let Some(s) = sessions.iter().find(|s| &s.acct == acct)
                        && let Err(e) = s.client.chat_presence(&acct.channel, *room, false).await
                    {
                        warn!(account = %acct.channel, "chat leave: {e}");
                    }
                    let joined = match (&chat, &w) {
                        (Some((a, r)), Some((b, s))) => a == b && r == s,
                        _ => false,
                    };
                    chat_refresh = w.is_some() && !joined;
                    chat = w;
                    next_chat = Instant::now();
                    if !joined {
                        chat_live = false;
                        for s in &sessions {
                            let room = chat.as_ref().filter(|(a, _)| *a == s.acct).and_then(|c| c.1);
                            s.live(LiveCmd::Room(room));
                        }
                    }
                    if chat.is_none() {
                        continue;
                    }
                }
                Some(Cmd::ChatTyping(on)) => {
                    if let Some((acct, Some(_))) = &chat
                        && let Some(s) = sessions.iter().find(|s| &s.acct == acct)
                    {
                        s.live(LiveCmd::Typing(on));
                    }
                    continue;
                }
                Some(Cmd::Flush) | None => {}
            },
            Some((acct, ev)) = lrx.recv() => {
                let here = |c: &Option<(Account, Option<i64>)>| {
                    matches!(c, Some((a, Some(_))) if *a == acct)
                };
                match ev {
                    LiveEvent::Open(open) => {
                        info!(account = %acct.channel, open, "live");
                        if !open && here(&chat) {
                            chat_live = false;
                        }
                    }
                    LiveEvent::Joined(r) => {
                        info!(account = %acct.channel, room = ?r, "live room");
                        if here(&chat) {
                            chat_live = r.is_some() && chat.as_ref().is_some_and(|c| c.1 == r);
                            // What came in while it wasn't watching.
                            next_chat = Instant::now();
                        }
                    }
                    LiveEvent::Changed { topic, kind, .. } => match kind.as_str() {
                        "chat" | "presence" if topic.starts_with("room:") && here(&chat) => {
                            next_chat = Instant::now();
                        }
                        // A DM copy stored for us, sent or received: the DM stream now.
                        "dm" => {
                            if let Some(s) = sessions.iter().find(|s| s.acct == acct) {
                                match solidified_sync::pull_direct(&s.client, &mut store, &acct).await {
                                    Ok(p) if p.changed > 0 => {
                                        let _ = events.send(json!({"v": 1, "event": "changed", "resource": "network"}).to_string());
                                    }
                                    Ok(_) => {}
                                    Err(e) => warn!(account = %acct.channel, "live dm: {e}"),
                                }
                            }
                        }
                        // `notify` kicked the transport already; `chat_remote`
                        // is a bookmarked room on another hub (not shown here).
                        _ => {}
                    },
                    LiveEvent::Typing { room, hashes } => {
                        let _ = events.send(json!({"v": 1, "event": "typing", "room": room, "hashes": hashes}).to_string());
                    }
                }
                continue;
            }
            Some((acct, res)) = nrx.recv() => {
                match res {
                    Ok(list) => {
                        store_notifications(&mut store, &acct, &list)?;
                        if deliver(&mut store, &acct, &cfg, &mut desktop_broken).await? {
                            let _ = events.send(json!({"v": 1, "event": "changed", "resource": "notifications"}).to_string());
                        }
                    }
                    Err(e) => warn!(account = %acct.channel, "notifications: {e}"),
                }
                continue;
            }
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = sigterm.recv() => return Ok(()),
        }

        // Chat: the rooms list when the view opens, the open room's messages every few seconds.
        if Instant::now() >= next_chat
            && let Some((acct, room)) = chat.clone()
            && (room.is_some() || chat_refresh)
        {
            next_chat = Instant::now() + if chat_live { CHAT_POLL_LIVE } else { CHAT_POLL };
            if let Some(s) = sessions.iter().find(|s| s.acct == acct) {
                let mut new = 0;
                if chat_refresh {
                    chat_refresh = false;
                    match solidified_sync::pull_chat_rooms(&s.client, &mut store, &acct).await {
                        Ok(_) => new += 1,
                        Err(e) => warn!(account = %acct.channel, "chat rooms: {e}"),
                    }
                    if let Some(room) = room
                        && let Err(e) = s.client.chat_presence(&acct.channel, room, true).await
                    {
                        warn!(account = %acct.channel, "chat join: {e}");
                    }
                }
                if let Some(room) = room {
                    match solidified_sync::pull_chat(&s.client, &mut store, &acct, room).await {
                        Ok(n) => new += n,
                        Err(e) => warn!(account = %acct.channel, "chat: {e}"),
                    }
                }
                if new > 0 {
                    let _ = events
                        .send(json!({"v": 1, "event": "changed", "resource": "chat"}).to_string());
                }
            }
            if Instant::now() < next_pull && flush_at.is_none_or(|f| Instant::now() < f) {
                continue;
            }
        }

        // A thread the TUI just opened: only that, then back to sleep.
        if let Some(uuid) = fetch_thread.take() {
            // A top no account has cached (an article or card opened from its
            // page) is fetched too, by the first account that can see it.
            let cached = sessions
                .iter()
                .any(|s| matches!(store.item(&s.acct, &uuid), Ok(Some(_))));
            let mut fetched = false;
            for s in &sessions {
                let top = match store.item(&s.acct, &uuid) {
                    Ok(Some(top)) => Some(top),
                    Ok(None) if !cached && !fetched => None,
                    _ => continue,
                };
                match solidified_sync::pull_any_thread(&s.client, &mut store, &s.acct, &uuid, top)
                    .await
                {
                    Ok(top) => {
                        fetched = true;
                        let _ = events.send(
                            json!({"v": 1, "event": "changed", "resource": "thread", "uuid": uuid})
                                .to_string(),
                        );
                        if let Some(dir) = &media_dir
                            && crate::media::prefetch_thread(&store, &s.client, &s.acct, dir, &top)
                                .await
                                .fetched
                                > 0
                        {
                            let _ = events.send(
                                json!({"v": 1, "event": "changed", "resource": "media"})
                                    .to_string(),
                            );
                        }
                    }
                    Err(e) => warn!(account = %s.acct.channel, "thread: {e}"),
                }
            }
            continue;
        }

        // Widget data for the page the TUI shows: only that, then back to sleep.
        if let Some((acct, docs)) = fetch_docs.take() {
            if let Some(s) = sessions.iter().find(|s| s.acct == acct) {
                let mut got = false;
                for d in &docs {
                    match solidified_sync::pull_widget_doc(&s.client, &mut store, &acct, d).await {
                        Ok(()) => got = true,
                        Err(e) => warn!(account = %acct.channel, "widget {d}: {e}"),
                    }
                }
                if got {
                    let _ = events
                        .send(json!({"v": 1, "event": "changed", "resource": "docs"}).to_string());
                    // Their pictures (a profile's avatar and cover…, an album's
                    // photos), now rather than at the next pull.
                    if let Some(dir) = &media_dir
                        && crate::media::prefetch(
                            &store,
                            &s.client,
                            &acct,
                            dir,
                            crate::media::PER_CYCLE,
                        )
                        .await
                        .fetched
                            + crate::media::prefetch_photos(&store, &s.client, &acct, dir, &docs)
                                .await
                                .fetched
                            > 0
                    {
                        let _ = events.send(
                            json!({"v": 1, "event": "changed", "resource": "media"}).to_string(),
                        );
                    }
                }
            }
            continue;
        }

        let pulling = Instant::now() >= next_pull;
        if pulling || sessions.is_empty() {
            sessions = load_sessions(&store, sessions, &http, &ntx, &ltx, &watched).await?;
            clients_tx.send_replace(
                sessions
                    .iter()
                    .map(|s| (s.acct.clone(), s.client.clone()))
                    .collect(),
            );
        }
        let mut changed = false;
        let mut offline = false;
        let mut error: Option<String> = None;
        for s in &mut sessions {
            let now = unix_now();
            let r = if pulling {
                match sync_account(&s.client, &mut store, &s.acct, now).await {
                    Ok((f, p)) if force_nav => {
                        solidified_sync::pull_nav(&s.client, &mut store, &s.acct)
                            .await
                            .map(|_| (f, p.changed + 1))
                    }
                    r => r.map(|(f, p)| (f, p.changed)),
                }
            } else {
                match flush_outbox(&s.client, &mut store, &s.acct, now).await {
                    // Our chat message went out: show it with the hub's copy now.
                    Ok(f) if f.chat_sent || f.chat_rooms_changed => {
                        next_chat = Instant::now();
                        // The rooms list again, if a room was made or changed.
                        chat_refresh |= f.chat_rooms_changed && chat.is_some();
                        Ok((f, 0))
                    }
                    // A connect/approve went out: refresh the list now, not in 6 h.
                    Ok(f) if f.connections_changed => {
                        solidified_sync::pull_connections(&s.client, &mut store, &s.acct)
                            .await
                            .map(|_| (f, 0))
                    }
                    r => r.map(|f| (f, 0)),
                }
            };
            match r {
                Ok((f, pulled)) => {
                    if pulling {
                        // Also on demand (`s` in the TUI), not only on the transport's timer.
                        match s.client.notifications().await {
                            Ok(list) => store_notifications(&mut store, &s.acct, &list)?,
                            Err(e) => warn!(account = %s.acct.channel, "notifications: {e}"),
                        }
                        if let Some(dir) = &media_dir {
                            changed |= crate::media::prefetch(
                                &store,
                                &s.client,
                                &s.acct,
                                dir,
                                crate::media::PER_CYCLE,
                            )
                            .await
                            .fetched
                                > 0;
                        }
                        // Synced folders (SYNC-DESIGN Part B). Re-resolved each cycle so
                        // accounts logged in later get theirs; a bad entry is logged, not fatal.
                        // ponytail: interval passes only, no file watcher; a big upload
                        // delays this cycle's other work.
                        match crate::files::configured(&files_cfg, &store, data_dir) {
                            Ok(roots) => {
                                for c in roots.iter().filter(|c| c.acct == s.acct) {
                                    let r = crate::files::pass(
                                        &store,
                                        &s.client,
                                        c,
                                        confirm_deletes,
                                        unix_now(),
                                    )
                                    .await;
                                    if r.changed()
                                        || r.aborted.is_some()
                                        || r.held_deletes > 0
                                        || r.errors > 0
                                    {
                                        info!(root = %crate::files::label(c), "files: {}", r.summary());
                                    }
                                    changed |= r.changed();
                                }
                            }
                            Err(e) => warn!("[[files]] config: {e}"),
                        }
                    }
                    changed |= deliver(&mut store, &s.acct, &cfg, &mut desktop_broken).await?;
                    if f.sent + f.failed + f.unknown + f.retrying + pulled > 0 {
                        changed = true;
                        info!(account = %s.acct.channel, sent = f.sent, failed = f.failed,
                              unknown = f.unknown, retrying = f.retrying, pulled, "sync");
                    }
                    if f.auth_failed {
                        error = Some(format!(
                            "{}: login required (`solidified-tui login`)",
                            s.acct.channel
                        ));
                    }
                }
                Err(SyncError::Api(e @ (ApiError::Connect(_) | ApiError::Network(_)))) => {
                    offline = true;
                    warn!(account = %s.acct.channel, "offline: {e}");
                }
                Err(SyncError::Api(e @ ApiError::Auth(_))) => {
                    error = Some(format!("{}: {e} (`solidified-tui login`)", s.acct.channel));
                    warn!(account = %s.acct.channel, "{e}");
                }
                Err(e) => {
                    error = Some(format!("{}: {e}", s.acct.channel));
                    warn!(account = %s.acct.channel, "{e}");
                }
            }
            if let Some(cookie) = s.changed_session() {
                let acct = s.acct.clone();
                // Keyring calls must not run on the async thread (see `secrets`).
                tokio::task::spawn_blocking(move || secrets::save(&acct, Kind::Session, &cookie))
                    .await??;
                info!(account = %s.acct.channel, "session renewed");
            }
        }

        if pulling {
            let watched = events.receiver_count() > 0;
            next_pull = Instant::now()
                + if offline {
                    let wait = probe;
                    probe = (probe * 2).min(PROBE_MAX);
                    wait
                } else if watched {
                    PULL_WATCHED
                } else {
                    PULL_IDLE
                };
            if !offline {
                probe = PROBE_MIN;
                status["last_sync"] = json!(unix_now());
            }
            status["online"] = json!(!offline && !sessions.is_empty());
            status["error"] = json!(error);
            let _ = store.prune_sent(7);
            // A confirmation covers exactly one pass; later deletes need their own.
            confirm_deletes = false;
            force_nav = false;
        }
        status["accounts"] = json!(sessions.len());
        status_tx.send_replace(status.clone());
        let _ = events.send(json!({"v": 1, "event": "status", "data": status}).to_string());
        if changed {
            let _ =
                events.send(json!({"v": 1, "event": "changed", "resource": "network"}).to_string());
        }
    }
}

/// Shows desktop alerts for new hub notifications and newly failed outbox rows,
/// then records them all as notified (also the suppressed ones) so nothing
/// alerts twice (SYNC-DESIGN A4). Returns whether anything new was recorded.
async fn deliver(
    store: &mut Store,
    acct: &Account,
    cfg: &NotifyConfig,
    broken: &mut bool,
) -> Result<bool> {
    let mut keys = Vec::new();
    let mut alerts = Vec::new();
    for n in store.unnotified(acct)? {
        keys.push(notify_key(n.notify_id));
        if cfg.hub {
            alerts.push(Alert {
                summary: n.name,
                body: n.message,
            });
        }
    }
    for r in store.unnotified_failures(acct)? {
        keys.push(outbox_failed_key(r.id));
        if cfg.outbox_failures {
            let what = match r.kind {
                OutboxKind::Post => "post",
                OutboxKind::Comment => "reply",
                OutboxKind::React => "like",
                OutboxKind::Dislike => "dislike",
                OutboxKind::Repeat => "repeat",
                OutboxKind::Star => "star",
                OutboxKind::NotifySeen | OutboxKind::NotifyAllSeen => "read marker",
                OutboxKind::Connect => "connection request",
                OutboxKind::Approve => "connection approval",
                OutboxKind::Chat => "chat message",
                OutboxKind::WidgetSlot => "widget layout change",
                OutboxKind::EventCreate => "new event",
                OutboxKind::EventEdit => "event change",
                OutboxKind::EventDelete => "event deletion",
                OutboxKind::TaskDone => "task update",
                OutboxKind::TaskCreate => "new task",
                OutboxKind::NoteCreate => "new note",
                OutboxKind::NoteEdit => "note change",
                OutboxKind::NoteDelete => "note deletion",
                OutboxKind::CollCreate => "new article, card or webpage",
                OutboxKind::CollEdit => "article, card or webpage change",
                OutboxKind::CollDelete => "article, card or webpage deletion",
                OutboxKind::WikiSave => "wiki page change",
                OutboxKind::WikiDelete => "wiki page deletion",
                OutboxKind::WikiCreate => "new wiki",
                OutboxKind::PhotoEdit => "photo change",
                OutboxKind::PhotoDelete => "photo deletion",
                OutboxKind::BookmarkAdd => "new bookmark",
                OutboxKind::BookmarkEdit => "bookmark change",
                OutboxKind::BookmarkDelete => "bookmark deletion",
                OutboxKind::SavedSearchAdd => "saved search",
                OutboxKind::SavedSearchDelete => "saved search removal",
                OutboxKind::NpAudience => "now-playing visibility",
                OutboxKind::Setting => "setting",
                OutboxKind::ManageDefault => "default channel",
                OutboxKind::Moderate => "moderation decision",
                OutboxKind::HubWrite | OutboxKind::HubCreate => "change",
                OutboxKind::MxSend => "Matrix message",
                OutboxKind::DraftSave => "draft",
                OutboxKind::DraftDelete => "draft deletion",
            };
            alerts.push(Alert {
                summary: format!("Couldn't send your {what}"),
                body: format!("{} (see `o` in the TUI)", r.last_error),
            });
        }
    }
    if keys.is_empty() {
        return Ok(false);
    }
    let shown = notify::plan(cfg, &alerts, chrono::Local::now().time());
    info!(account = %acct.channel, new = keys.len(), shown = shown.len(), "alerts");
    if !*broken && !shown.is_empty() {
        // Blocking D-Bus call: off the async thread (see `notify`).
        let r =
            tokio::task::spawn_blocking(move || shown.iter().try_for_each(notify::show)).await?;
        if let Err(e) = r {
            // No notification daemon (headless, no D-Bus): say so once, keep running.
            warn!("desktop notifications unavailable, disabled until restart: {e}");
            *broken = true;
        }
    }
    store.mark_notified(acct, &keys)?;
    Ok(true)
}

/// Keeps existing sessions and loads accounts added since (e.g. `solidified-tui login`
/// while the daemon runs), starting a notification transport for each.
async fn load_sessions(
    store: &Store,
    mut have: Vec<Session>,
    http: &solidified_api::HttpClient,
    ntx: &UnboundedSender<NotifyMsg>,
    ltx: &UnboundedSender<(Account, LiveEvent)>,
    watched: &Arc<AtomicBool>,
) -> Result<Vec<Session>> {
    let accounts = store.accounts()?;
    have.retain(|s| accounts.contains(&s.acct));
    for acct in accounts {
        if have.iter().any(|s| s.acct == acct) {
            continue;
        }
        let http = http.clone();
        let loaded = tokio::task::spawn_blocking(move || Session::load(&acct, &http)).await??;
        if let Some(mut s) = loaded {
            info!(account = %s.acct.channel, hub = %s.acct.hub, "account loaded");
            // The hub's live layer, if it runs one: a `notify` frame polls at
            // once, and the poll slows down while the socket is up.
            let (open, kick) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let (tx, acct, k) = (ltx.clone(), s.acct.clone(), kick.clone());
            let on_event = move |e: LiveEvent| {
                if matches!(&e, LiveEvent::Changed { kind, .. } if kind == "notify") {
                    k.notify_one();
                }
                let _ = tx.send((acct.clone(), e));
            };
            let task = tokio::spawn(solidified_sync::live::run(
                s.client.clone(),
                cmd_rx,
                on_event,
                open.clone(),
            ));
            s.live = Some((cmd_tx, task));
            let mut t =
                PollingTransport::new(s.client.clone(), watched.clone()).with_live(open, kick);
            let (tx, acct) = (ntx.clone(), s.acct.clone());
            s.transport = Some(tokio::spawn(async move {
                loop {
                    let r = t.next().await.map_err(|e| e.to_string());
                    if tx.send((acct.clone(), r)).is_err() {
                        return;
                    }
                }
            }));
            have.push(s);
        }
    }
    Ok(have)
}

/// Logs `nick` in with `from`'s stored password (one hub account shares it
/// across its channels) and stores it as a new account. A login by nick lands
/// on that channel (`Handlers/Login.php`), and so does every re-login, since
/// `Session::load` uses the nick as the username; so this never needs core's
/// session-wide channel switch (`POST /spa/manage {switch_to}`).
async fn add_channel(
    store: &Store,
    http: &solidified_api::HttpClient,
    from: &Account,
    nick: &str,
) -> Result<()> {
    let acct = Account {
        hub: from.hub.clone(),
        channel: nick.to_owned(),
    };
    if store.accounts()?.contains(&acct) {
        return Ok(());
    }
    let f = from.clone();
    let password = tokio::task::spawn_blocking(move || secrets::load(&f, Kind::Password))
        .await??
        .context("no stored password for this channel; use `solidified-tui login`")?;
    let hub = solidified_api::Hub::parse(&from.hub)?;
    let creds = solidified_api::Credentials {
        username: nick.to_owned(),
        password: password.clone(),
    };
    let (auth, got) = SessionAuth::login(http.clone(), hub.clone(), creds).await?;
    if got != nick {
        bail!("the hub signed in {got:?}, not {nick:?}");
    }
    let client = Client::new(http.clone(), hub, auth);
    let viewer = client.viewer().await?;
    let session = client.auth().session().to_string();
    let a = acct.clone();
    tokio::task::spawn_blocking(move || {
        secrets::save(&a, Kind::Session, &session)?;
        secrets::save(&a, Kind::Password, &password)
    })
    .await??;
    store.add_account(&acct, &viewer.name)?;
    Ok(())
}

/// The IPC side of Matrix.
#[derive(Clone)]
struct Matrix {
    tx: tokio::sync::mpsc::UnboundedSender<crate::matrix::MCmd>,
    state: tokio::sync::watch::Receiver<Value>,
}

/// The IPC side of the Jellyfin player.
#[derive(Clone)]
struct Player {
    tx: tokio::sync::mpsc::UnboundedSender<crate::player::PCmd>,
    state: tokio::sync::watch::Receiver<Value>,
}

#[cfg(unix)]
async fn accept_loop(
    listener: tokio::net::UnixListener,
    cmds: tokio::sync::mpsc::UnboundedSender<Cmd>,
    events: tokio::sync::broadcast::Sender<String>,
    status: tokio::sync::watch::Receiver<Value>,
    player: Player,
    matrix: Matrix,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(handle(
            stream,
            cmds.clone(),
            events.clone(),
            status.clone(),
            player.clone(),
            matrix.clone(),
        ));
    }
}

#[cfg(unix)]
async fn handle(
    stream: tokio::net::UnixStream,
    cmds: tokio::sync::mpsc::UnboundedSender<Cmd>,
    events: tokio::sync::broadcast::Sender<String>,
    status: tokio::sync::watch::Receiver<Value>,
    player: Player,
    matrix: Matrix,
) -> Result<()> {
    use crate::matrix::MCmd;
    use crate::player::PCmd;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = req["id"].clone();
        let reply = |ok: bool, data: Value| {
            let mut v = json!({"v": crate::ipc::VERSION, "id": id, "ok": ok});
            v[if ok { "data" } else { "error" }] = data;
            v.to_string() + "\n"
        };
        if req["v"] != json!(crate::ipc::VERSION) {
            w.write_all(reply(false, json!("unsupported protocol version")).as_bytes())
                .await?;
            continue;
        }
        let out = match req["op"].as_str().unwrap_or("") {
            "ping" => reply(true, Value::Null),
            "status" => reply(true, status.borrow().clone()),
            "sync_now" => {
                let _ = cmds.send(Cmd::SyncNow);
                reply(true, Value::Null)
            }
            "flush" => {
                let _ = cmds.send(Cmd::Flush);
                let _ = matrix.tx.send(MCmd::Flush);
                reply(true, Value::Null)
            }
            "confirm_deletes" => {
                let _ = cmds.send(Cmd::ConfirmDeletes);
                reply(true, Value::Null)
            }
            "fetch_thread" => match req["uuid"].as_str() {
                // Same shape rule as the API client: uuids only, never paths.
                Some(u)
                    if !u.is_empty()
                        && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') =>
                {
                    let _ = cmds.send(Cmd::FetchThread(u.to_owned()));
                    reply(true, Value::Null)
                }
                _ => reply(false, json!("fetch_thread needs a uuid")),
            },
            // {"hub","channel","room"?}: chat view open (room: inside one); {}: closed.
            // {"typing": bool}: we are typing in the open room (live layer only).
            "chat_typing" => {
                let _ = cmds.send(Cmd::ChatTyping(req["typing"].as_bool().unwrap_or(false)));
                reply(true, Value::Null)
            }
            "chat_watch" => match (req["hub"].as_str(), req["channel"].as_str()) {
                (Some(hub), Some(channel)) => {
                    let acct = Account {
                        hub: hub.into(),
                        channel: channel.into(),
                    };
                    let _ = cmds.send(Cmd::ChatWatch(Some((acct, req["room"].as_i64()))));
                    reply(true, Value::Null)
                }
                _ => {
                    let _ = cmds.send(Cmd::ChatWatch(None));
                    reply(true, Value::Null)
                }
            },
            // {"hub","channel","nick"}: sign the account's channel `nick` in.
            "import_post" => match (
                req["hub"].as_str(),
                req["channel"].as_str(),
                req["url"].as_str(),
            ) {
                (Some(hub), Some(channel), Some(url))
                    if url.starts_with("https://") && url.len() <= 2048 =>
                {
                    let acct = Account {
                        hub: hub.into(),
                        channel: channel.into(),
                    };
                    let _ = cmds.send(Cmd::ImportPost(acct, url.to_owned()));
                    reply(true, Value::Null)
                }
                _ => reply(
                    false,
                    json!("import_post needs hub, channel and an https:// url"),
                ),
            },
            "add_channel" => match (
                req["hub"].as_str(),
                req["channel"].as_str(),
                req["nick"].as_str(),
            ) {
                (Some(hub), Some(channel), Some(nick))
                    if solidified_api::Hub::parse(hub).is_ok()
                        && !nick.is_empty()
                        && nick.len() <= 255
                        && nick
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c)) =>
                {
                    let from = Account {
                        hub: hub.into(),
                        channel: channel.into(),
                    };
                    let _ = cmds.send(Cmd::AddChannel(from, nick.to_owned()));
                    reply(true, Value::Null)
                }
                _ => reply(false, json!("add_channel needs hub, channel and a nick")),
            },
            // {"hub","channel","docs":[names]}: widget documents to refresh.
            "fetch_docs" => match (
                req["hub"].as_str(),
                req["channel"].as_str(),
                req["docs"].as_array(),
            ) {
                (Some(hub), Some(channel), Some(docs)) => {
                    let docs: Vec<String> = docs
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|d| match d.strip_prefix("i:") {
                            // An instance key (the hub's KEY_PATTERN), resolved
                            // through the cached layout when fetched.
                            Some(k) => {
                                !k.is_empty()
                                    && k.len() <= 90
                                    && k.chars()
                                        .all(|c| c.is_ascii_alphanumeric() || "._-#".contains(c))
                            }
                            None => solidified_sync::widget_doc_path(d, channel).is_some(),
                        })
                        .map(str::to_owned)
                        .collect();
                    let acct = Account {
                        hub: hub.into(),
                        channel: channel.into(),
                    };
                    let _ = cmds.send(Cmd::FetchDocs(acct, docs));
                    reply(true, Value::Null)
                }
                _ => reply(false, json!("fetch_docs needs hub, channel and docs")),
            },
            // Jellyfin player (crate::player). Library docs: {"doc"}; play:
            // {"items": [BaseItemDto…], "index"}; control: {"cmd"}.
            "jf_state" => reply(true, player.state.borrow().clone()),
            "jf_reload" => {
                let _ = player.tx.send(PCmd::Reload);
                reply(true, Value::Null)
            }
            "jf_fetch" => match req["doc"].as_str() {
                Some(d) if !d.is_empty() && d.len() <= 200 => {
                    let _ = player.tx.send(PCmd::Fetch(d.to_owned()));
                    reply(true, Value::Null)
                }
                _ => reply(false, json!("jf_fetch needs a doc")),
            },
            "jf_play" => match (
                serde_json::from_value::<Vec<solidified_api::jellyfin::JfItem>>(
                    req["items"].clone(),
                ),
                req["index"].as_u64(),
            ) {
                (Ok(items), Some(i)) if (i as usize) < items.len() => {
                    let _ = player.tx.send(PCmd::Play(items, i as usize));
                    reply(true, Value::Null)
                }
                _ => reply(false, json!("jf_play needs items and an index")),
            },
            "jf_ctl" => match req["cmd"].as_str() {
                Some(
                    c @ ("toggle" | "next" | "prev" | "stop" | "fwd" | "back" | "fav" | "vol+"
                    | "vol-" | "mute"),
                ) => {
                    let _ = player.tx.send(PCmd::Ctl(c.to_owned()));
                    reply(true, Value::Null)
                }
                _ => reply(false, json!("unknown player command")),
            },
            // Matrix (crate::matrix): {"room": id|null, "limit": N} while the
            // tab shows a room / the list, {"off": true} when it closes;
            // mx_media {"key", "source", "size"}: an image for the viewer.
            "mx_state" => reply(true, matrix.state.borrow().clone()),
            "mx_reload" => {
                let _ = matrix.tx.send(MCmd::Reload);
                reply(true, Value::Null)
            }
            "mx_watch" => {
                let w = (req["off"] != true)
                    .then(|| json!({"room": req["room"].as_str(), "limit": req["limit"].as_u64()}));
                let _ = matrix.tx.send(MCmd::Watch(w));
                reply(true, Value::Null)
            }
            "mx_media" => match (req["key"].as_str(), req["source"].as_object()) {
                (Some(k), Some(_)) if k.starts_with("mx:") && k.len() < 300 => {
                    let m = json!({"key": k, "source": req["source"], "size": req["size"]});
                    let _ = matrix.tx.send(MCmd::Media(m));
                    reply(true, Value::Null)
                }
                _ => reply(false, json!("mx_media needs a key and a source")),
            },
            "subscribe_events" => {
                w.write_all(reply(true, Value::Null).as_bytes()).await?;
                let mut rx = events.subscribe();
                // Send the current status right away so the subscriber needn't wait a cycle.
                let first =
                    json!({"v": 1, "event": "status", "data": *status.borrow()}).to_string() + "\n";
                w.write_all(first.as_bytes()).await?;
                loop {
                    tokio::select! {
                        ev = rx.recv() => match ev {
                            Ok(ev) => w.write_all((ev + "\n").as_bytes()).await?,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(_) => return Ok(()),
                        },
                        line = lines.next_line() => if line?.is_none() { return Ok(()) },
                    }
                }
            }
            _ => reply(false, json!("unsupported")),
        };
        w.write_all(out.as_bytes()).await?;
    }
    Ok(())
}
