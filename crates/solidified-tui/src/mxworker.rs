//! The Matrix worker (ARCHITECTURE "Matrix"): the only code that runs
//! matrix-sdk. The daemon starts it as a child process
//! (`solidified-tui matrix-worker`) while the TUI shows the Matrix tab, while
//! messages are queued, and briefly every few minutes for notifications; it
//! exits when its stdin closes, so the SDK's memory goes back to the OS.
//! Also behind the CLI's `mx login|recover|logout`.
//!
//! Protocol, JSON lines. stdin (daemon → worker):
//!   `{"op":"watch","room":"!id"|null,"limit":N}`  the TUI shows the list / a
//!   room's newest N events (default 50, at most 1000)
//!   `{"op":"send","id":N,"txn":"…","room":"!id","body":"…","rel":"…"}`
//!   (`rel`: see `solidified_store::Action::MxSend`)
//!   `{"op":"media","key":"mx:…","source":{"url"|"file":…}}`  download (and
//!   decrypt) an image into the media cache, then `{"media":key}`
//! stdout (worker → daemon):
//!   `{"doc":"rooms"|"room:!id","value":…}`, `{"synced":true}` after each sync,
//!   `{"sent":N}`, `{"failed":N,"error":"…","retry":bool}`,
//!   `{"alert":{"room","sender","body"}}`, `{"log":"…"}` (a warning),
//!   `{"fatal":"…"}` (then it exits).
//!
//! One process at a time uses the SDK store (`<data>/matrix/`), guarded by
//! `<data>/matrix.lock`: the worker gives up if the CLI holds it.

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::encryption::{BackupDownloadStrategy, EncryptionSettings};
use matrix_sdk::room::MessagesOptions;
use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
use matrix_sdk::ruma::events::receipt::ReceiptThread;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedTransactionId};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{Client, LoopCtrl, Room, RoomState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

/// A warning for the daemon's log.
fn warn(msg: String) {
    emit(json!({ "log": msg }));
}

/// What the keyring holds (`secrets::matrix_*`).
#[derive(Serialize, Deserialize)]
pub struct Saved {
    pub homeserver: String,
    pub session: MatrixSession,
    /// Encrypts the SDK's sqlite store (it holds the E2EE keys).
    pub passphrase: String,
}

/// Events a room document holds unless the TUI asks for more (history).
const TIMELINE: usize = 50;
const TIMELINE_MAX: usize = 1000;
/// Largest image the viewer downloads.
const MEDIA_MAX: u64 = 25 << 20;

fn store_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("matrix")
}

/// Exclusive use of the SDK store. `wait`: block until free (CLI); else
/// `None` when someone holds it (worker).
fn lock(data_dir: &Path, wait: bool) -> Result<Option<File>> {
    let f = File::create(data_dir.join("matrix.lock")).context("cannot create the lock file")?;
    if wait {
        f.lock()?;
        return Ok(Some(f));
    }
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn builder(data_dir: &Path, passphrase: &str) -> matrix_sdk::ClientBuilder {
    Client::builder()
        .sqlite_store(store_dir(data_dir), Some(passphrase))
        .with_encryption_settings(EncryptionSettings {
            auto_enable_cross_signing: true,
            backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
            auto_enable_backups: true,
        })
}

async fn restore(data_dir: &Path, s: &Saved) -> Result<Client> {
    let c = builder(data_dir, &s.passphrase)
        .homeserver_url(&s.homeserver)
        .build()
        .await?;
    c.matrix_auth()
        .restore_session(s.session.clone(), RoomLoadSettings::default())
        .await?;
    Ok(c)
}

fn load(data_dir: &Path) -> Result<Saved> {
    let raw = crate::secrets::matrix_load(data_dir)?
        .context("not signed in to Matrix (`solidified-tui mx login`)")?;
    serde_json::from_str(&raw).context("the stored Matrix session is unreadable")
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// `mx login`: a new device with a fresh store. Returns the user id.
/// `mx login`: a new device with a fresh store. Password when the server
/// offers it (asked through `password`), else, or with `sso`, single sign-on
/// in the browser. Returns the user id.
pub fn login(
    data_dir: &Path,
    user: &str,
    homeserver: Option<&str>,
    sso: bool,
    password: impl FnOnce() -> Result<String>,
) -> Result<String> {
    let _lock = lock(data_dir, true)?;
    let old = crate::secrets::matrix_load(data_dir)?;
    let mut key = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut key)?;
    let passphrase: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let saved = runtime()?.block_on(async {
        // Signing in again: end the old device on its server (best effort).
        if let Some(Ok(o)) = old.as_deref().map(serde_json::from_str::<Saved>)
            && let Ok(c) = restore(data_dir, &o).await
        {
            let _ = c.matrix_auth().logout().await;
        }
        let _ = std::fs::remove_dir_all(store_dir(data_dir));
        let b = builder(data_dir, &passphrase);
        let b = match homeserver {
            Some(h) => b.homeserver_url(h),
            // @user:server → the server's .well-known, else https://server.
            None => b.server_name_or_homeserver_url(user.rsplit_once(':').map_or(user, |p| p.1)),
        };
        let c = b.build().await?;
        let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
        let device = format!("solidified-tui ({})", host.trim());
        use matrix_sdk::ruma::api::client::session::get_login_types::v3::LoginType;
        let flows = c.matrix_auth().get_login_types().await?.flows;
        let has_password = flows.iter().any(|f| matches!(f, LoginType::Password(_)));
        let has_sso = flows.iter().any(|f| matches!(f, LoginType::Sso(_)));
        if has_password && !sso {
            c.matrix_auth()
                .login_username(user, &password()?)
                .initial_device_display_name(&device)
                .await?;
        } else if has_sso || sso {
            // Asked for explicitly: try it even if the server doesn't list it.
            let token = sso_token(&c).await?;
            c.matrix_auth()
                .login_token(&token)
                .initial_device_display_name(&device)
                .await?;
        } else {
            anyhow::bail!(
                "this server offers neither password nor single sign-on login (OAuth-only servers aren't supported yet)"
            );
        }
        anyhow::Ok(Saved {
            homeserver: c.homeserver().to_string(),
            session: c
                .matrix_auth()
                .session()
                .context("no session after login")?,
            passphrase,
        })
    })?;
    let id = saved.session.meta.user_id.to_string();
    crate::secrets::matrix_save(data_dir, Some(&serde_json::to_string(&saved)?))?;
    Ok(id)
}

/// Single sign-on: the browser goes to the server's SSO page, which sends
/// it back to a one-shot listener on 127.0.0.1 with `?loginToken=`. When the
/// browser runs elsewhere (SSH), the address it ends on can be pasted instead.
async fn sso_token(c: &Client) -> Result<String> {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
    let url = c.matrix_auth().get_sso_login_url(&redirect, None).await?;
    println!("Sign in in your browser:\n\n  {url}\n");
    if crate::tui::open_url(&url).is_err() {
        println!("(Couldn't open a browser: open the address above yourself.)");
    }
    println!(
        "If the browser is on another machine, paste the address it ends on (it starts with {redirect}) here."
    );
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    // Closed or not a terminal: only the listener.
    let mut pasting = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let wait = tokio::time::sleep(Duration::from_secs(600));
    tokio::pin!(wait);
    loop {
        tokio::select! {
            conn = listener.accept() => {
                let (mut s, _) = conn?;
                let mut lines = BufReader::new(&mut s).lines();
                let first = lines.next_line().await?.unwrap_or_default();
                let token = login_token_in(&first);
                let reply = if token.is_some() {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n\
                     <p>Signed in. You can close this tab and go back to the terminal.</p>"
                } else {
                    "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n"
                };
                let _ = s.write_all(reply.as_bytes()).await;
                if let Some(t) = token {
                    return Ok(t);
                }
            }
            line = stdin.next_line(), if pasting => match line? {
                None => pasting = false,
                Some(l) => match login_token_in(&l) {
                    Some(t) => return Ok(t),
                    None => println!("No loginToken in that; paste the whole address."),
                },
            },
            _ = &mut wait => anyhow::bail!("no sign-in within 10 minutes"),
        }
    }
}

/// The `loginToken` in a redirect: an HTTP request line (`GET /?loginToken=…
/// HTTP/1.1`) or a pasted URL. Percent-decoded.
fn login_token_in(s: &str) -> Option<String> {
    let query = s.split_whitespace().find(|w| w.contains("loginToken="))?;
    let raw = query
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("loginToken="))?;
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                i += 1;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    let t = String::from_utf8(out).ok()?;
    (!t.is_empty()).then_some(t)
}

/// `mx recover`: import the cross-signing and backup keys from secret storage
/// (recovery key or passphrase), so this device is verified and older
/// encrypted messages decrypt.
pub fn recover(data_dir: &Path, key: &str) -> Result<()> {
    let s = load(data_dir)?;
    let _lock = lock(data_dir, true)?;
    runtime()?.block_on(async {
        let c = restore(data_dir, &s).await?;
        // Account data (the secret storage key description) comes with a sync.
        c.sync_once(SyncSettings::default()).await?;
        c.encryption().recovery().recover(key).await?;
        c.encryption().wait_for_e2ee_initialization_tasks().await;
        anyhow::Ok(())
    })
}

/// `mx verify`: emoji verification of this device with another of yours
/// (the web's Verification.tsx, started from this side). `matches` shows the
/// seven emoji and says whether the other device shows the same.
pub fn verify(data_dir: &Path, matches: impl Fn(&str) -> bool + Send + 'static) -> Result<()> {
    use matrix_sdk::encryption::verification::VerificationRequestState as Req;
    let s = load(data_dir)?;
    let _lock = lock(data_dir, true)?;
    runtime()?.block_on(async {
        let c = restore(data_dir, &s).await?;
        c.sync_once(SyncSettings::default()).await?;
        let c2 = c.clone();
        let sync = tokio::spawn(async move {
            let _ = c2
                .sync(SyncSettings::default().timeout(Duration::from_secs(5)))
                .await;
        });
        let tick = || tokio::time::sleep(Duration::from_millis(300));
        let me = c.user_id().context("no user id")?.to_owned();
        let identity =
            c.encryption().get_user_identity(&me).await?.context(
                "your account has no cross-signing yet: set up encryption in Element first",
            )?;
        let req = identity.request_verification().await?;
        println!("Accept the request on your other device (Element shows it), then pick emoji.");
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        let sas = loop {
            match req.state() {
                Req::Ready { .. } => {
                    if let Some(sas) = req.start_sas().await? {
                        break sas;
                    }
                }
                Req::Transitioned { verification } => match verification.sas() {
                    // The other device started the emoji step itself.
                    Some(sas) => {
                        sas.accept().await?;
                        break sas;
                    }
                    None => anyhow::bail!("the other device chose a method other than emoji"),
                },
                Req::Cancelled(i) => anyhow::bail!("cancelled: {}", i.reason()),
                Req::Done => anyhow::bail!("already done"),
                _ => {}
            }
            if std::time::Instant::now() > deadline {
                anyhow::bail!("no answer within 5 minutes");
            }
            tick().await;
        };
        let emoji = loop {
            if let Some(e) = sas.emoji() {
                break e;
            }
            if sas.is_cancelled() {
                anyhow::bail!("cancelled by the other device");
            }
            tick().await;
        };
        let shown: Vec<String> = emoji
            .iter()
            .map(|e| format!("{} {}", e.symbol, e.description))
            .collect();
        let shown = shown.join("   ");
        let ok = tokio::task::spawn_blocking(move || matches(&shown)).await?;
        if !ok {
            sas.mismatch().await?;
            anyhow::bail!("the emoji didn't match; nothing was verified");
        }
        sas.confirm().await?;
        while !sas.is_done() {
            if sas.is_cancelled() {
                anyhow::bail!("cancelled by the other device");
            }
            tick().await;
        }
        // The other device now sends the backup key: let it arrive.
        tokio::time::sleep(Duration::from_secs(5)).await;
        c.encryption().wait_for_e2ee_initialization_tasks().await;
        sync.abort();
        anyhow::Ok(())
    })
}

/// `mx logout`: end the device on the server, forget the token and the keys.
pub fn logout(data_dir: &Path) -> Result<bool> {
    let Some(raw) = crate::secrets::matrix_load(data_dir)? else {
        return Ok(false);
    };
    let _lock = lock(data_dir, true)?;
    if let Ok(s) = serde_json::from_str::<Saved>(&raw) {
        let r = runtime()?.block_on(async {
            restore(data_dir, &s).await?.matrix_auth().logout().await?;
            anyhow::Ok(())
        });
        if let Err(e) = r {
            eprintln!("Couldn't end the session on the server ({e}); forgetting it here anyway.");
        }
    }
    crate::secrets::matrix_save(data_dir, None)?;
    let _ = std::fs::remove_dir_all(store_dir(data_dir));
    Ok(true)
}

/// One timeline line for an event (raw JSON, decrypted where possible):
/// `(kind, text)`, or `None` for events not shown (edits, reactions,
/// profile changes, most state).
pub fn describe(ev: &Value) -> Option<(&'static str, String)> {
    let c = &ev["content"];
    let body = c["body"].as_str().unwrap_or("").to_owned();
    Some(match ev["type"].as_str()? {
        "m.room.message" => {
            // ponytail: edits are skipped, the original stays; show m.new_content if missed.
            if c["m.relates_to"]["rel_type"] == "m.replace" {
                return None;
            }
            match c["msgtype"].as_str() {
                None => ("deleted", "(deleted)".into()),
                Some("m.emote") => ("emote", format!("* {body}")),
                Some("m.image") => ("file", format!("[image] {body}")),
                Some("m.video") => ("file", format!("[video] {body}")),
                Some("m.audio") => ("file", format!("[audio] {body}")),
                Some("m.file") => ("file", format!("[file] {body}")),
                Some("m.notice") => ("notice", body),
                Some(_) => ("text", body),
            }
        }
        "m.sticker" => ("file", format!("[sticker] {body}")),
        "m.room.encrypted" => ("encrypted", "🔒 can't decrypt this message (yet)".into()),
        "m.call.invite"
        | "m.call.notify"
        | "m.rtc.notification"
        | "org.matrix.msc4075.call.notify"
        | "org.matrix.msc4075.rtc.notification" => (
            "call",
            "📞 started a call: join it on the web or in Element".into(),
        ),
        "m.room.member" => {
            let now = c["membership"].as_str()?;
            if ev["unsigned"]["prev_content"]["membership"].as_str() == Some(now) {
                return None;
            }
            match now {
                "join" => ("state", "joined".into()),
                "leave" => ("state", "left".into()),
                "invite" => (
                    "state",
                    format!("invited {}", c["displayname"].as_str().unwrap_or("someone")),
                ),
                _ => return None,
            }
        }
        _ => return None,
    })
}

enum Ev {
    /// A stdin line; `None`: stdin closed.
    Line(Option<String>),
    /// A sync response arrived; the rooms it touched.
    Synced(Vec<OwnedRoomId>),
    Alert(Value),
    Fatal(String),
}

fn emit(v: Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// `solidified-tui matrix-worker --since <ms>`: alerts only for events after `since`.
pub fn run(data_dir: &Path, since: u64) -> Result<()> {
    // No tracing subscriber: the SDK logs expected 404s (no key backup…) as
    // errors. Our own warnings go to the daemon's log as `{"log"}` lines.
    let s = match load(data_dir) {
        Ok(s) => s,
        Err(e) => {
            emit(json!({ "fatal": e.to_string() }));
            return Ok(());
        }
    };
    let Some(_lock) = lock(data_dir, false)? else {
        emit(json!({"fatal": "busy: `solidified-tui mx …` is using the Matrix store"}));
        return Ok(());
    };
    runtime()?.block_on(serve(data_dir, s, since))
}

async fn serve(data_dir: &Path, s: Saved, since: u64) -> Result<()> {
    let c = match restore(data_dir, &s).await {
        Ok(c) => c,
        Err(e) => {
            emit(json!({ "fatal": format!("{e}") }));
            return Ok(());
        }
    };
    let me = c.user_id().context("no user id")?.to_owned();
    let (tx, mut rx) = mpsc::unbounded_channel::<Ev>();
    let watched: Arc<Mutex<Option<OwnedRoomId>>> = Arc::default();

    let t = tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            let l = lines.next_line().await.ok().flatten();
            let end = l.is_none();
            if t.send(Ev::Line(l)).is_err() || end {
                return;
            }
        }
    });

    // Push rules decide what alerts (the SDK evaluates them after decryption).
    let (t, w, me2) = (tx.clone(), watched.clone(), me.clone());
    c.register_notification_handler(move |n, room: Room, _| {
        let (t, w, me) = (t.clone(), w.clone(), me2.clone());
        async move {
            use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedTimelineEvent as E;
            let ev = match &n.event {
                E::Sync(e) => e.deserialize_as::<Value>(),
                E::Stripped(e) => e.deserialize_as::<Value>(),
            };
            let Ok(ev) = ev else {
                return;
            };
            let ts = ev["origin_server_ts"].as_u64().unwrap_or(0);
            if ev["sender"] == me.as_str()
                || ts <= since
                || w.lock().ok().and_then(|w| w.clone()).as_deref() == Some(room.room_id())
            {
                return;
            }
            let Some((_, text)) = describe(&ev) else {
                return;
            };
            let sender = ev["sender"].as_str().unwrap_or("");
            let name = match room.get_member_no_sync(&user_id(sender)).await {
                Ok(Some(m)) => m.name().to_owned(),
                _ => sender.to_owned(),
            };
            let room_name = room
                .display_name()
                .await
                .map(|n| n.to_string())
                .unwrap_or_else(|_| room.room_id().to_string());
            let _ = t.send(Ev::Alert(
                json!({"room": room_name, "sender": name, "body": text}),
            ));
        }
    })
    .await;

    // First sync without the long poll: a poll-only run (the daemon's alert
    // check) is done in about a second instead of 30.
    match c
        .sync_once(SyncSettings::default().timeout(Duration::ZERO))
        .await
    {
        Ok(resp) => {
            let _ = tx.send(Ev::Synced(resp.rooms.joined.keys().cloned().collect()));
        }
        Err(e) if is_auth(&e) => {
            emit(json!({ "fatal": format!("{e} (`solidified-tui mx login`)") }));
            return Ok(());
        }
        Err(e) => warn(format!("matrix sync: {e}")),
    }
    let (c2, t) = (c.clone(), tx.clone());
    tokio::spawn(async move {
        let settings = SyncSettings::default().timeout(Duration::from_secs(30));
        let r = c2
            .sync_with_result_callback(settings, |r| {
                let t = t.clone();
                async move {
                    match r {
                        Ok(resp) => {
                            let rooms = resp.rooms.joined.keys().cloned().collect();
                            let _ = t.send(Ev::Synced(rooms));
                            Ok(LoopCtrl::Continue)
                        }
                        // A revoked token: stop and say so; anything else is retried.
                        Err(e) if is_auth(&e) => Err(e),
                        Err(e) => {
                            warn(format!("matrix sync: {e}"));
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            Ok(LoopCtrl::Continue)
                        }
                    }
                }
            })
            .await;
        if let Err(e) = r {
            let _ = t.send(Ev::Fatal(format!("{e} (`solidified-tui mx login`)")));
        }
    });

    let mut last_read: Option<OwnedEventId> = None;
    let mut limit = TIMELINE;
    while let Some(ev) = rx.recv().await {
        match ev {
            Ev::Line(None) => break,
            Ev::Line(Some(l)) => {
                let Ok(req) = serde_json::from_str::<Value>(&l) else {
                    continue;
                };
                match req["op"].as_str() {
                    Some("watch") => {
                        let room = req["room"].as_str().and_then(|r| r.parse().ok());
                        *watched.lock().unwrap_or_else(|e| e.into_inner()) = room.clone();
                        limit = req["limit"]
                            .as_u64()
                            .map_or(TIMELINE, |n| n as usize)
                            .clamp(1, TIMELINE_MAX);
                        last_read = None;
                        publish_rooms(&c).await;
                        if let Some(r) = room.and_then(|r: OwnedRoomId| c.get_room(&r)) {
                            last_read = publish_timeline(&r, last_read, limit).await;
                        }
                    }
                    Some("media") => {
                        let key = req["key"].as_str().unwrap_or("").to_owned();
                        match fetch_media(&c, data_dir, &req).await {
                            Ok(()) => emit(json!({ "media": key })),
                            Err(e) => warn(format!("matrix image: {e}")),
                        }
                    }
                    Some("send") => {
                        let id = req["id"].as_i64().unwrap_or(0);
                        let out = send(&c, &req, limit).await;
                        emit(match out {
                            Ok(()) => json!({ "sent": id }),
                            Err((error, retry)) => {
                                json!({"failed": id, "error": error, "retry": retry})
                            }
                        });
                    }
                    _ => {}
                }
            }
            Ev::Synced(touched) => {
                publish_rooms(&c).await;
                let w = watched.lock().ok().and_then(|w| w.clone());
                if let Some(w) = w
                    && touched.contains(&w)
                    && let Some(r) = c.get_room(&w)
                {
                    last_read = publish_timeline(&r, last_read, limit).await;
                }
                emit(json!({"synced": true}));
            }
            Ev::Alert(a) => emit(json!({ "alert": a })),
            Ev::Fatal(e) => {
                emit(json!({ "fatal": e }));
                break;
            }
        }
    }
    Ok(())
}

fn user_id(sender: &str) -> matrix_sdk::ruma::OwnedUserId {
    sender
        .parse()
        .unwrap_or_else(|_| "@unknown:invalid".parse().expect("valid user id"))
}

fn is_auth(e: &matrix_sdk::Error) -> bool {
    e.as_client_api_error()
        .is_some_and(|e| e.status_code.as_u16() == 401)
}

/// The event to send for a queued message and its relation (`rel`, see
/// `solidified_store::Action::MxSend`): `(type, content)`, or `Err(id)` for a
/// redaction of `id`.
pub fn outgoing(body: &str, rel: &Value) -> Result<(&'static str, Value), String> {
    let text = |extra: Value| {
        let mut c = json!({"msgtype": "m.text", "body": body});
        if let (Some(c), Value::Object(e)) = (c.as_object_mut(), extra) {
            c.extend(e);
        }
        c
    };
    if let Some(id) = rel["redact"].as_str() {
        return Err(id.to_owned());
    }
    Ok(if let Some(id) = rel["react"].as_str() {
        (
            "m.reaction",
            json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": id, "key": body}}),
        )
    } else if let Some(id) = rel["edit"].as_str() {
        let mut c = text(json!({
            "m.new_content": {"msgtype": "m.text", "body": body},
            "m.relates_to": {"rel_type": "m.replace", "event_id": id},
        }));
        c["body"] = json!(format!("* {body}"));
        ("m.room.message", c)
    } else if let Some(id) = rel["reply"].as_str() {
        (
            "m.room.message",
            text(json!({"m.relates_to": {"m.in_reply_to": {"event_id": id}}})),
        )
    } else {
        ("m.room.message", text(Value::Null))
    })
}

async fn send(c: &Client, req: &Value, limit: usize) -> Result<(), (String, bool)> {
    let room: OwnedRoomId = req["room"]
        .as_str()
        .and_then(|r| r.parse().ok())
        .ok_or(("bad room id".to_owned(), false))?;
    let room = c
        .get_room(&room)
        .filter(|r| r.state() == RoomState::Joined)
        .ok_or(("not in that room any more".to_owned(), false))?;
    let txn: OwnedTransactionId = req["txn"].as_str().unwrap_or("").into();
    let body = req["body"].as_str().unwrap_or("");
    let rel: Value = serde_json::from_str(req["rel"].as_str().unwrap_or("")).unwrap_or_default();
    // 4xx other than rate limiting won't get better by retrying.
    let fail = |msg: String, status: Option<u16>| {
        let s = status.unwrap_or(0);
        (msg, !(400..500).contains(&s) || s == 429)
    };
    match outgoing(body, &rel) {
        Err(id) => {
            let id: OwnedEventId = id.parse().map_err(|_| ("bad event id".to_owned(), false))?;
            room.redact(&id, None, Some(txn))
                .await
                .map(|_| ())
                .map_err(|e| {
                    let s = e.as_client_api_error().map(|e| e.status_code.as_u16());
                    fail(e.to_string(), s)
                })?;
        }
        Ok((kind, content)) => {
            room.send_raw(kind, content)
                .with_transaction_id(&txn)
                .await
                .map(|_| ())
                .map_err(|e| {
                    let s = e.as_client_api_error().map(|e| e.status_code.as_u16());
                    fail(e.to_string(), s)
                })?;
        }
    }
    if let Some(r) = c.get_room(room.room_id()) {
        publish_timeline(&r, None, limit).await;
    }
    Ok(())
}

/// Downloads (and decrypts) an image for the viewer into the media cache.
async fn fetch_media(c: &Client, data_dir: &Path, req: &Value) -> Result<()> {
    use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
    let key = req["key"].as_str().context("no key")?;
    if req["size"].as_u64().unwrap_or(0) > MEDIA_MAX {
        anyhow::bail!("larger than {} MB", MEDIA_MAX >> 20);
    }
    let source = serde_json::from_value(req["source"].clone())?;
    let bytes = c
        .media()
        .get_media_content(
            &MediaRequestParameters {
                source,
                format: MediaFormat::File,
            },
            false,
        )
        .await?;
    let dir = crate::media::dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let path = crate::media::path_for(&dir, key);
    let part = path.with_extension("part");
    std::fs::write(&part, bytes)?;
    std::fs::rename(&part, &path)?;
    Ok(())
}

async fn publish_rooms(c: &Client) {
    let mut out = Vec::new();
    for r in c.joined_rooms().into_iter().chain(c.invited_rooms()) {
        let name = r
            .display_name()
            .await
            .map(|n| n.to_string())
            .unwrap_or_else(|_| r.room_id().to_string());
        let u = r.unread_notification_counts();
        out.push(json!({
            "id": r.room_id(),
            "name": name,
            "unread": u.notification_count,
            "highlight": u.highlight_count,
            "encrypted": r.encryption_state().is_encrypted(),
            "dm": r.is_direct().await.unwrap_or(false),
            "invite": r.state() == RoomState::Invited,
            "ts": r.latest_event_timestamp().map(|t| u64::from(t.0)),
        }));
    }
    emit(json!({"doc": "rooms", "value": out}));
}

/// Publishes the room's newest `limit` events (paged backwards) and marks
/// the newest read. Returns the event the read receipt is on.
async fn publish_timeline(
    r: &Room,
    last_read: Option<OwnedEventId>,
    limit: usize,
) -> Option<OwnedEventId> {
    let mut chunk = Vec::new();
    let mut from = None;
    while chunk.len() < limit {
        let mut o = MessagesOptions::backward();
        o.limit = ((limit - chunk.len()).min(100) as u32).into();
        o.from = from.clone();
        let m = match r.messages(o).await {
            Ok(m) => m,
            Err(e) => {
                warn(format!("matrix messages: {e}"));
                return last_read;
            }
        };
        let n = m.chunk.len();
        chunk.extend(m.chunk);
        match m.end {
            Some(end) if n > 0 => from = Some(end),
            _ => break,
        }
    }
    let newest = chunk
        .first()
        .and_then(|e| e.event_id().map(ToOwned::to_owned));
    let events: Vec<Value> = chunk
        .iter()
        .rev()
        .filter_map(|e| e.raw().deserialize_as::<Value>().ok())
        .collect();
    let mut names: HashMap<String, String> = HashMap::new();
    for e in &events {
        let sender = e["sender"].as_str().unwrap_or("").to_owned();
        if let std::collections::hash_map::Entry::Vacant(v) = names.entry(sender) {
            let n = match r.get_member_no_sync(&user_id(v.key())).await {
                Ok(Some(m)) => m.name().to_owned(),
                _ => v.key().clone(),
            };
            v.insert(n);
        }
    }
    let me = r.own_user_id().as_str();
    let out = assemble(&events, me, |s| names.get(s).cloned().unwrap_or_default());
    emit(json!({"doc": format!("room:{}", r.room_id()), "value": out}));
    match newest {
        Some(e) if last_read.as_ref() != Some(&e) => {
            if let Err(err) = r
                .send_single_receipt(ReceiptType::Read, ReceiptThread::Unthreaded, e.clone())
                .await
            {
                warn(format!("matrix read receipt: {err}"));
            }
            Some(e)
        }
        _ => last_read,
    }
}

/// A reply's legacy fallback (`> <@who> quoted` lines, then a blank line).
fn strip_reply_fallback(text: &str) -> String {
    let mut lines = text.lines().peekable();
    if lines.peek().is_none_or(|l| !l.starts_with('>')) {
        return text.to_owned();
    }
    while lines.peek().is_some_and(|l| l.starts_with('>')) {
        lines.next();
    }
    if lines.peek() == Some(&"") {
        lines.next();
    }
    lines.collect::<Vec<_>>().join("\n")
}

/// The room document from events (oldest first): one entry per shown event,
/// `{id, sender, name, ts, kind, text, edited, reply_to, reactions, media}`.
/// Edits (by the original sender only) replace the text, reactions are
/// counted per key (`mine`: our reaction's event id, to take it back), replies
/// point at their target.
pub fn assemble(events: &[Value], me: &str, name: impl Fn(&str) -> String) -> Vec<Value> {
    let mut edits: HashMap<&str, (&str, String)> = HashMap::new();
    let mut reactions: HashMap<&str, Vec<(&str, &str, &str)>> = HashMap::new();
    for e in events {
        let rel = &e["content"]["m.relates_to"];
        let (Some(target), Some(sender)) = (rel["event_id"].as_str(), e["sender"].as_str()) else {
            continue;
        };
        match (e["type"].as_str(), rel["rel_type"].as_str()) {
            (Some("m.room.message"), Some("m.replace")) => {
                let n = &e["content"]["m.new_content"];
                if let Some(b) = n["body"].as_str() {
                    let b = if n["msgtype"] == "m.emote" {
                        format!("* {b}")
                    } else {
                        b.to_owned()
                    };
                    edits.insert(target, (sender, b));
                }
            }
            (Some("m.reaction"), Some("m.annotation")) => {
                if let (Some(k), Some(id)) = (rel["key"].as_str(), e["event_id"].as_str()) {
                    reactions.entry(target).or_default().push((k, sender, id));
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for e in events {
        let Some((kind, mut text)) = describe(e) else {
            continue;
        };
        let id = e["event_id"].as_str().unwrap_or("");
        let sender = e["sender"].as_str().unwrap_or("");
        let c = &e["content"];
        let mut edited = false;
        if let Some((by, body)) = edits.get(id)
            && *by == sender
            && matches!(kind, "text" | "notice" | "emote")
        {
            text = body.clone();
            edited = true;
        }
        let reply_to = c["m.relates_to"]["m.in_reply_to"]["event_id"].as_str();
        if reply_to.is_some() && !edited {
            text = strip_reply_fallback(&text);
        }
        let mut grouped: Vec<Value> = Vec::new();
        for (k, who, rid) in reactions.get(id).into_iter().flatten() {
            match grouped.iter_mut().find(|g| g["key"] == *k) {
                Some(g) => g["count"] = json!(g["count"].as_u64().unwrap_or(0) + 1),
                None => grouped.push(json!({"key": k, "count": 1, "mine": null})),
            }
            if *who == me
                && let Some(g) = grouped.iter_mut().find(|g| g["key"] == *k)
            {
                g["mine"] = json!(rid);
            }
        }
        let media = match (e["type"].as_str(), c["msgtype"].as_str()) {
            (Some("m.sticker"), _) | (_, Some("m.image")) => {
                let source = if c["url"].is_string() {
                    json!({ "url": c["url"] })
                } else {
                    json!({ "file": c["file"] })
                };
                json!({"source": source, "size": c["info"]["size"]})
            }
            _ => Value::Null,
        };
        out.push(json!({
            "id": id,
            "sender": sender,
            "name": name(sender),
            "ts": e["origin_server_ts"],
            "kind": kind,
            "text": text,
            "edited": edited,
            "reply_to": reply_to,
            "reactions": grouped,
            "media": media,
        }));
    }
    out
}

/// The signed-in Matrix ID, if any (keyring: call off the async thread).
pub fn user(data_dir: &Path) -> Option<String> {
    load(data_dir)
        .ok()
        .map(|s| s.session.meta.user_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_reactions_and_replies_fold_into_their_targets() {
        let ev = |id: &str, sender: &str, ty: &str, content: Value| json!({"event_id": id, "sender": sender, "type": ty, "origin_server_ts": 1, "content": content});
        let events = [
            ev(
                "$a",
                "@bob:x",
                "m.room.message",
                json!({"msgtype": "m.text", "body": "helo"}),
            ),
            ev(
                "$b",
                "@me:x",
                "m.room.message",
                json!({"msgtype": "m.text",
                "body": "> <@bob:x> helo\n\nhi bob", "m.relates_to": {"m.in_reply_to": {"event_id": "$a"}}}),
            ),
            ev(
                "$e",
                "@bob:x",
                "m.room.message",
                json!({"msgtype": "m.text", "body": "* hello",
                "m.new_content": {"msgtype": "m.text", "body": "hello"},
                "m.relates_to": {"rel_type": "m.replace", "event_id": "$a"}}),
            ),
            // bob can't edit my message.
            ev(
                "$f",
                "@bob:x",
                "m.room.message",
                json!({"msgtype": "m.text", "body": "* hacked",
                "m.new_content": {"msgtype": "m.text", "body": "hacked"},
                "m.relates_to": {"rel_type": "m.replace", "event_id": "$b"}}),
            ),
            ev(
                "$r1",
                "@me:x",
                "m.reaction",
                json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": "$a", "key": "👍"}}),
            ),
            ev(
                "$r2",
                "@bob:x",
                "m.reaction",
                json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": "$a", "key": "👍"}}),
            ),
            ev(
                "$r3",
                "@bob:x",
                "m.reaction",
                json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": "$a", "key": "🎉"}}),
            ),
            ev(
                "$i",
                "@bob:x",
                "m.room.message",
                json!({"msgtype": "m.image", "body": "cat.png", "url": "mxc://x/cat", "info": {"size": 10}}),
            ),
        ];
        let out = assemble(&events, "@me:x", |s| s.to_owned());
        assert_eq!(out.len(), 3, "edits and reactions aren't entries");
        assert_eq!(out[0]["text"], "hello");
        assert_eq!(out[0]["edited"], true);
        assert_eq!(
            out[0]["reactions"],
            json!([{"key": "👍", "count": 2, "mine": "$r1"}, {"key": "🎉", "count": 1, "mine": null}])
        );
        assert_eq!(out[1]["text"], "hi bob", "reply fallback stripped");
        assert_eq!(out[1]["reply_to"], "$a");
        assert_eq!(out[1]["edited"], false);
        assert_eq!(out[2]["media"]["source"], json!({"url": "mxc://x/cat"}));
    }

    #[test]
    fn outgoing_events_carry_their_relation() {
        let (t, c) = outgoing("hi", &json!({"reply": "$a"})).unwrap();
        assert_eq!(
            (t, &c["m.relates_to"]["m.in_reply_to"]["event_id"]),
            ("m.room.message", &json!("$a"))
        );
        let (_, c) = outgoing("fixed", &json!({"edit": "$a"})).unwrap();
        assert_eq!(c["body"], "* fixed");
        assert_eq!(c["m.new_content"]["body"], "fixed");
        let (t, c) = outgoing("👍", &json!({"react": "$a"})).unwrap();
        assert_eq!((t, &c["m.relates_to"]["key"]), ("m.reaction", &json!("👍")));
        assert_eq!(outgoing("", &json!({"redact": "$r"})), Err("$r".to_owned()));
        assert_eq!(
            outgoing("plain", &Value::Null).unwrap().1,
            json!({"msgtype": "m.text", "body": "plain"})
        );
    }

    #[test]
    fn sso_redirects_yield_the_token() {
        assert_eq!(
            login_token_in("GET /?loginToken=abc%2Bdef HTTP/1.1").as_deref(),
            Some("abc+def")
        );
        assert_eq!(
            login_token_in("  http://127.0.0.1:4711/?x=1&loginToken=syt_Zm9v_1 \n").as_deref(),
            Some("syt_Zm9v_1")
        );
        assert_eq!(login_token_in("GET /favicon.ico HTTP/1.1"), None);
        assert_eq!(login_token_in("GET /?loginToken= HTTP/1.1"), None);
        assert_eq!(
            login_token_in("GET /?loginToken=%4 HTTP/1.1").as_deref(),
            Some("%4")
        );
    }

    #[test]
    fn describes_what_the_timeline_shows() {
        let d = |v: Value| describe(&v);
        assert_eq!(
            d(json!({"type":"m.room.message","content":{"msgtype":"m.text","body":"hi"}})),
            Some(("text", "hi".into()))
        );
        assert_eq!(
            d(
                json!({"type":"m.room.message","content":{"msgtype":"m.text","body":"* fix",
                "m.relates_to":{"rel_type":"m.replace"}}})
            ),
            None,
            "edits are skipped"
        );
        assert_eq!(
            d(json!({"type":"m.room.message","content":{}})),
            Some(("deleted", "(deleted)".into()))
        );
        assert_eq!(
            d(json!({"type":"m.room.encrypted","content":{}}))
                .unwrap()
                .0,
            "encrypted"
        );
        assert_eq!(
            d(json!({"type":"m.call.invite","content":{}})).unwrap().0,
            "call"
        );
        assert_eq!(
            d(
                json!({"type":"m.room.member","content":{"membership":"join"},
                "unsigned":{"prev_content":{"membership":"join"}}})
            ),
            None,
            "profile changes are skipped"
        );
        assert_eq!(
            d(json!({"type":"m.room.member","content":{"membership":"leave"}})),
            Some(("state", "left".into()))
        );
        assert_eq!(d(json!({"type":"m.reaction","content":{}})), None);
    }
}
