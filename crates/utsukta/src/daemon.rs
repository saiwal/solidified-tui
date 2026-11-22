//! `utsukta daemon`: sync and outbox in the background (ARCHITECTURE §7).
//!
//! One current-thread runtime and one loop. It sleeps until the earliest of: the
//! next pull, the next due outbox row, an IPC request, or a shutdown signal.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use solidified_api::{ApiError, Client, Cookies, SessionAuth};
use solidified_store::{Account, Store};
use solidified_sync::{SyncError, flush_outbox, sync_account};
use tracing::{info, warn};

use crate::secrets::{self, Kind};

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
    pub client: Client<SessionAuth>,
    saved: Cookies,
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
            client: Client::new(http.clone(), hub, auth),
            saved,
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
}

pub fn run(data_dir: &Path) -> Result<()> {
    let Some(_lock) = try_lock(data_dir)? else {
        bail!(
            "another utsukta daemon (or a running `utsukta sync`) already uses {}",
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
    eprintln!("utsukta daemon running; log: {}", log.display());

    let store = Store::open(&data_dir.join("utsukta.db"))?;
    let recovered = store.recover_interrupted()?;
    if recovered > 0 {
        info!(recovered, "outbox rows interrupted by a previous crash");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let socket = crate::ipc::socket_path(data_dir);
    let result = runtime.block_on(serve(store, &socket));
    let _ = std::fs::remove_file(&socket);
    info!("daemon stopped");
    result
}

#[cfg(not(unix))]
async fn serve(_: Store, _: &Path) -> Result<()> {
    bail!("the daemon is not supported on this platform yet")
}

#[cfg(unix)]
async fn serve(mut store: Store, socket: &Path) -> Result<()> {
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
    tokio::spawn(accept_loop(listener, cmd_tx, events.clone(), status_rx));

    let mut sigterm = signal(SignalKind::terminate())?;
    let http = solidified_api::http_client()?;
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
        let wake = flush_at.map_or(next_pull, |f| f.min(next_pull));
        tokio::select! {
            _ = tokio::time::sleep_until(wake.into()) => {}
            cmd = cmd_rx.recv() => match cmd {
                Some(Cmd::SyncNow) => next_pull = Instant::now(),
                Some(Cmd::Flush) | None => {}
            },
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = sigterm.recv() => return Ok(()),
        }

        let pulling = Instant::now() >= next_pull;
        if pulling || sessions.is_empty() {
            sessions = load_sessions(&store, sessions, &http).await?;
        }
        let mut changed = false;
        let mut offline = false;
        let mut error: Option<String> = None;
        for s in &mut sessions {
            let now = unix_now();
            let r = if pulling {
                sync_account(&s.client, &mut store, &s.acct, now)
                    .await
                    .map(|(f, p)| (f, p.changed))
            } else {
                flush_outbox(&s.client, &mut store, &s.acct, now)
                    .await
                    .map(|f| (f, 0))
            };
            match r {
                Ok((f, pulled)) => {
                    if f.sent + f.failed + f.unknown + f.retrying + pulled > 0 {
                        changed = true;
                        info!(account = %s.acct.channel, sent = f.sent, failed = f.failed,
                              unknown = f.unknown, retrying = f.retrying, pulled, "sync");
                    }
                    if f.auth_failed {
                        error = Some(format!(
                            "{}: login required (`utsukta login`)",
                            s.acct.channel
                        ));
                    }
                }
                Err(SyncError::Api(e @ (ApiError::Connect(_) | ApiError::Network(_)))) => {
                    offline = true;
                    warn!(account = %s.acct.channel, "offline: {e}");
                }
                Err(SyncError::Api(e @ ApiError::Auth(_))) => {
                    error = Some(format!("{}: {e} (`utsukta login`)", s.acct.channel));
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

/// Keeps existing sessions and loads accounts added since (e.g. `utsukta login`
/// while the daemon runs).
async fn load_sessions(
    store: &Store,
    mut have: Vec<Session>,
    http: &solidified_api::HttpClient,
) -> Result<Vec<Session>> {
    let accounts = store.accounts()?;
    have.retain(|s| accounts.contains(&s.acct));
    for acct in accounts {
        if have.iter().any(|s| s.acct == acct) {
            continue;
        }
        let http = http.clone();
        let loaded = tokio::task::spawn_blocking(move || Session::load(&acct, &http)).await??;
        if let Some(s) = loaded {
            info!(account = %s.acct.channel, hub = %s.acct.hub, "account loaded");
            have.push(s);
        }
    }
    Ok(have)
}

#[cfg(unix)]
async fn accept_loop(
    listener: tokio::net::UnixListener,
    cmds: tokio::sync::mpsc::UnboundedSender<Cmd>,
    events: tokio::sync::broadcast::Sender<String>,
    status: tokio::sync::watch::Receiver<Value>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(handle(stream, cmds.clone(), events.clone(), status.clone()));
    }
}

#[cfg(unix)]
async fn handle(
    stream: tokio::net::UnixStream,
    cmds: tokio::sync::mpsc::UnboundedSender<Cmd>,
    events: tokio::sync::broadcast::Sender<String>,
    status: tokio::sync::watch::Receiver<Value>,
) -> Result<()> {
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
                reply(true, Value::Null)
            }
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
