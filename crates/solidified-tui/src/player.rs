//! The Jellyfin player, daemon side (ARCHITECTURE "Jellyfin player").
//!
//! One task owns: the Jellyfin session (from the keyring), an `mpv` child
//! driven over its JSON IPC socket, the play queue, playback reporting to
//! Jellyfin, "now playing" pushes to the hub, and the library documents the
//! TUI browses (`hub_docs` under [`doc_account`], keys `jf:<doc>`).
//!
//! mpv runs only while something plays (it is quit on stop and at the end of
//! the queue), so an idle daemon carries no player. Audio plays with
//! `vid=no`; a video opens mpv's own window.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use solidified_api::jellyfin::{Jellyfin, JfItem, JfPage, JfSession};
use solidified_api::{ApiError, Client, SessionAuth};
use solidified_store::{Account, Store};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{info, warn};

pub enum PCmd {
    /// Fetch a library document (see [`fetch`]) or a cover (`cover:<id>`).
    Fetch(String),
    /// Replace the queue and play `index`.
    Play(Vec<JfItem>, usize),
    /// toggle | next | prev | stop | fwd | back | fav | vol+ | vol- | seek <s> | seekto <s>
    Ctl(String),
    /// The keyring session changed (`jf login` / `jf logout`).
    Reload,
}

/// Hub clients to push "now playing" to (the daemon's logged-in accounts).
pub type Clients = watch::Receiver<Vec<(Account, Arc<Client<SessionAuth>>)>>;

/// Where library documents live in `hub_docs` (not a hub account).
pub fn doc_account() -> Account {
    Account {
        hub: "jellyfin".into(),
        channel: "library".into(),
    }
}

/// Cache key of a cover in the media dir (`media::path_for`).
pub fn cover_key(cover_id: &str) -> String {
    format!("jellyfin:cover:{cover_id}")
}

const TICK: Duration = Duration::from_secs(1);
const REPORT_EVERY: Duration = Duration::from_secs(10);
/// The hub drops a "now playing" older than 20 minutes (`JellyfinNowPlaying::STALE_SECONDS`).
const PRESENCE_EVERY: Duration = Duration::from_secs(5 * 60);
const COVER_PX: u32 = 300;
const COVER_MAX: usize = 2 << 20;
/// Most entries a list document keeps (pages of 100).
const LIST_MAX: u32 = 5000;

struct Mpv {
    child: tokio::process::Child,
    w: OwnedWriteHalf,
    lines: Lines<BufReader<OwnedReadHalf>>,
}

impl Mpv {
    async fn start(sock: &Path) -> Result<Self> {
        let _ = std::fs::remove_file(sock);
        let child = tokio::process::Command::new("mpv")
            .args([
                "--idle=yes",
                "--no-terminal",
                "--audio-display=no",
                "--title=solidified-tui",
            ])
            .arg(format!("--input-ipc-server={}", sock.display()))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start mpv (is it installed?)")?;
        for _ in 0..50 {
            if let Ok(s) = UnixStream::connect(sock).await {
                let (r, w) = s.into_split();
                let mut m = Self {
                    child,
                    w,
                    lines: BufReader::new(r).lines(),
                };
                m.send(json!(["observe_property", 4, "pause"])).await?;
                return Ok(m);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("mpv did not open its control socket")
    }

    async fn send(&mut self, cmd: Value) -> Result<()> {
        let line = json!({ "command": cmd }).to_string() + "\n";
        self.w.write_all(line.as_bytes()).await?;
        Ok(())
    }

    async fn ask(&mut self, prop: &str, id: u64) -> Result<()> {
        let line =
            json!({ "command": ["get_property", prop], "request_id": id }).to_string() + "\n";
        self.w.write_all(line.as_bytes()).await?;
        Ok(())
    }
}

#[derive(Default)]
struct State {
    queue: Vec<JfItem>,
    index: usize,
    /// mpv is playing (or paused on) `queue[index]`.
    active: bool,
    paused: bool,
    pos: f64,
    dur: f64,
    volume: f64,
    error: Option<String>,
}

impl State {
    fn current(&self) -> Option<&JfItem> {
        self.active.then(|| self.queue.get(self.index)).flatten()
    }

    fn to_json(&self, server: Option<&JfSession>) -> Value {
        json!({
            "server": server.map(|s| json!({"name": s.name, "user": s.user_name, "url": s.server})),
            "queue": self.queue,
            "index": self.index,
            "active": self.active,
            "paused": self.paused,
            "pos": self.pos,
            "dur": self.dur,
            "volume": self.volume,
            "error": self.error,
        })
    }
}

/// Loads the keyring session (blocking keyring call off the async thread).
async fn load_session(http: &solidified_api::HttpClient) -> Option<Jellyfin> {
    let raw = tokio::task::spawn_blocking(crate::secrets::jellyfin_load)
        .await
        .ok()?;
    match raw {
        Ok(Some(raw)) => match serde_json::from_str::<JfSession>(&raw) {
            Ok(s) => Some(Jellyfin::new(http.clone(), s)),
            Err(e) => {
                warn!("jellyfin: stored session unreadable: {e}");
                None
            }
        },
        Ok(None) => None,
        Err(e) => {
            warn!("jellyfin: {e}");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    db: PathBuf,
    media_dir: Option<PathBuf>,
    mpv_sock: PathBuf,
    mut rx: mpsc::UnboundedReceiver<PCmd>,
    events: broadcast::Sender<String>,
    state_tx: watch::Sender<Value>,
    clients: Clients,
) {
    let store = match Store::open(&db) {
        Ok(s) => s,
        Err(e) => {
            warn!("jellyfin: cannot open the store: {e}");
            return;
        }
    };
    let http = match solidified_api::http_client() {
        Ok(h) => h,
        Err(e) => {
            warn!("jellyfin: {e}");
            return;
        }
    };
    let mut jf = load_session(&http).await;
    let mut mpv: Option<Mpv> = None;
    let mut st = State {
        volume: 100.0,
        ..Default::default()
    };
    let mut last_report = Instant::now();
    let mut last_presence = Instant::now();
    let publish = |st: &State, jf: &Option<Jellyfin>| {
        let v = st.to_json(jf.as_ref().map(|j| &j.session));
        state_tx.send_replace(v.clone());
        if events.receiver_count() > 0 {
            let _ = events.send(json!({"v": 1, "event": "player", "data": v}).to_string());
        }
    };
    publish(&st, &jf);

    loop {
        let line = async {
            match &mut mpv {
                Some(m) => m.lines.next_line().await,
                None => std::future::pending().await,
            }
        };
        let tick = async {
            if st.active {
                tokio::time::sleep(TICK).await
            } else {
                std::future::pending().await
            }
        };
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                st.error = None;
                match cmd {
                    PCmd::Reload => {
                        if let Some(m) = mpv.take() {
                            stop(&mut st, m, jf.as_ref()).await;
                        }
                        jf = load_session(&http).await;
                        let _ = store.forget_docs(&doc_account(), "jf:");
                        changed(&events);
                    }
                    PCmd::Fetch(doc) => match &jf {
                        None => st.error = Some("Not signed in to Jellyfin (`solidified-tui jf login`).".into()),
                        Some(j) => {
                            let r = if let Some(id) = doc.strip_prefix("cover:") {
                                match &media_dir {
                                    Some(dir) => save_cover(j, id, dir).await,
                                    None => Ok(()),
                                }
                            } else {
                                match fetch(j, &doc).await {
                                    Ok(v) => store.put_doc(&doc_account(), &format!("jf:{doc}"), &v.to_string()).map_err(|e| e.to_string()),
                                    Err(e) => Err(e.to_string()),
                                }
                            };
                            match r {
                                Ok(()) => changed(&events),
                                Err(e) => {
                                    warn!(doc, "jellyfin: {e}");
                                    st.error = Some(format!("Jellyfin: {e}"));
                                }
                            }
                        }
                    },
                    PCmd::Play(items, index) => {
                        if jf.is_none() {
                            st.error = Some("Not signed in to Jellyfin (`solidified-tui jf login`).".into());
                        } else if index < items.len() {
                            if let Some(cur) = st.current().cloned() {
                                report(jf.as_ref(), "stopped", &cur, st.pos, false).await;
                            }
                            st.queue = items;
                            st.index = index;
                            if let Err(e) = play(&mut st, &mut mpv, jf.as_ref(), &mpv_sock, media_dir.as_deref()).await {
                                st.error = Some(e.to_string());
                            }
                            presence(opted_in(&clients, &store), &st).await;
                            last_presence = Instant::now();
                        }
                    }
                    PCmd::Ctl(c) => {
                        let mut track_changed = false;
                        match (c.as_str(), &mut mpv) {
                            ("toggle", Some(m)) => { let _ = m.send(json!(["cycle", "pause"])).await; }
                            ("fwd", Some(m)) => { let _ = m.send(json!(["seek", 10, "relative"])).await; }
                            ("back", Some(m)) => { let _ = m.send(json!(["seek", -10, "relative"])).await; }
                            ("vol+", Some(m)) => { let _ = m.send(json!(["add", "volume", 5])).await; }
                            ("vol-", Some(m)) => { let _ = m.send(json!(["add", "volume", -5])).await; }
                            ("mute", Some(m)) => { let _ = m.send(json!(["cycle", "mute"])).await; }
                            // From MPRIS: `seek <relative secs>` / `seekto <absolute secs>`.
                            (c, Some(m)) if c.starts_with("seek") => {
                                if let Some((how, secs)) = c.split_once(' ')
                                    && let Ok(secs) = secs.parse::<f64>()
                                {
                                    let mode = if how == "seekto" { "absolute" } else { "relative" };
                                    let _ = m.send(json!(["seek", secs, mode])).await;
                                }
                            }
                            ("toggle", None) if !st.queue.is_empty() => track_changed = true,
                            ("next", _) if st.index + 1 < st.queue.len() => {
                                if let Some(cur) = st.current().cloned() {
                                    report(jf.as_ref(), "stopped", &cur, st.pos, false).await;
                                }
                                st.index += 1;
                                track_changed = true;
                            }
                            ("prev", Some(m)) if st.pos > 5.0 || st.index == 0 => {
                                let _ = m.send(json!(["seek", 0, "absolute"])).await;
                            }
                            ("prev", _) if st.index > 0 => {
                                if let Some(cur) = st.current().cloned() {
                                    report(jf.as_ref(), "stopped", &cur, st.pos, false).await;
                                }
                                st.index -= 1;
                                track_changed = true;
                            }
                            ("stop", _) => {
                                if let Some(m) = mpv.take() {
                                    stop(&mut st, m, jf.as_ref()).await;
                                }
                                presence(opted_in(&clients, &store), &st).await;
                            }
                            ("fav", _) => {
                                let idx = st.index;
                                if let (Some(j), Some(item)) = (&jf, st.queue.get_mut(idx)) {
                                    match j.set_favorite(&item.id, !item.is_favorite()).await {
                                        Ok(fav) => {
                                            item.user_data.get_or_insert_default().is_favorite = fav;
                                            let _ = store.forget_doc(&doc_account(), "jf:favorites");
                                        }
                                        Err(e) => st.error = Some(format!("Jellyfin: {e}")),
                                    }
                                }
                            }
                            _ => {}
                        }
                        if track_changed {
                            if let Err(e) = play(&mut st, &mut mpv, jf.as_ref(), &mpv_sock, media_dir.as_deref()).await {
                                st.error = Some(e.to_string());
                            }
                            presence(opted_in(&clients, &store), &st).await;
                            last_presence = Instant::now();
                        }
                    }
                }
                publish(&st, &jf);
            }
            line = line => {
                let line = match line {
                    Ok(Some(l)) => l,
                    // mpv quit or crashed (or its window was closed).
                    _ => {
                        if let Some(m) = mpv.take() {
                            stop(&mut st, m, jf.as_ref()).await;
                        }
                        presence(opted_in(&clients, &store), &st).await;
                        publish(&st, &jf);
                        continue;
                    }
                };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                match (v["event"].as_str(), v["request_id"].as_u64()) {
                    (_, Some(1)) => st.pos = v["data"].as_f64().unwrap_or(st.pos),
                    (_, Some(2)) => st.dur = v["data"].as_f64().unwrap_or(st.dur),
                    (_, Some(3)) => st.volume = v["data"].as_f64().unwrap_or(st.volume),
                    (Some("property-change"), _) if v["id"] == 4 && st.active => {
                        let paused = v["data"].as_bool().unwrap_or(false);
                        if paused == st.paused {
                            continue;
                        }
                        st.paused = paused;
                        if let Some(cur) = st.current().cloned() {
                            report(jf.as_ref(), "progress", &cur, st.pos, st.paused).await;
                        }
                        presence(opted_in(&clients, &store), &st).await;
                        publish(&st, &jf);
                    }
                    (Some("end-file"), _) => match v["reason"].as_str() {
                        Some("eof") | Some("error") => {
                            if v["reason"] == "error" {
                                st.error = Some(format!("mpv could not play it ({})", v["file_error"].as_str().unwrap_or("error")));
                            }
                            if let Some(cur) = st.current().cloned() {
                                report(jf.as_ref(), "stopped", &cur, st.dur, false).await;
                            }
                            if st.index + 1 < st.queue.len() {
                                st.index += 1;
                                if let Err(e) = play(&mut st, &mut mpv, jf.as_ref(), &mpv_sock, media_dir.as_deref()).await {
                                    st.error = Some(e.to_string());
                                }
                            } else if let Some(m) = mpv.take() {
                                st.pos = 0.0;
                                stop(&mut st, m, None).await;
                            }
                            presence(opted_in(&clients, &store), &st).await;
                            last_presence = Instant::now();
                            publish(&st, &jf);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            _ = tick => {
                if let Some(m) = &mut mpv {
                    let _ = m.ask("time-pos", 1).await;
                    let _ = m.ask("duration", 2).await;
                    let _ = m.ask("volume", 3).await;
                }
                if last_report.elapsed() >= REPORT_EVERY && !st.paused {
                    last_report = Instant::now();
                    if let Some(cur) = st.current().cloned() {
                        report(jf.as_ref(), "progress", &cur, st.pos, false).await;
                    }
                }
                if last_presence.elapsed() >= PRESENCE_EVERY && !st.paused {
                    last_presence = Instant::now();
                    presence(opted_in(&clients, &store), &st).await;
                }
                publish(&st, &jf);
            }
        }
    }
    if let Some(m) = mpv.take() {
        stop(&mut st, m, jf.as_ref()).await;
    }
}

fn changed(events: &broadcast::Sender<String>) {
    let _ = events.send(json!({"v": 1, "event": "changed", "resource": "jellyfin"}).to_string());
}

/// Plays `st.queue[st.index]`, starting mpv when needed.
async fn play(
    st: &mut State,
    mpv: &mut Option<Mpv>,
    jf: Option<&Jellyfin>,
    sock: &Path,
    media_dir: Option<&Path>,
) -> Result<()> {
    let Some(j) = jf else { return Ok(()) };
    let item = st.queue[st.index].clone();
    if mpv.is_none() {
        *mpv = Some(Mpv::start(sock).await?);
    }
    let m = mpv.as_mut().expect("started above");
    let resume = item.resume_at();
    m.send(json!([
        "set_property",
        "vid",
        if item.is_video() { "auto" } else { "no" }
    ]))
    .await?;
    m.send(json!([
        "set_property",
        "start",
        if resume > 0.0 {
            format!("{resume}")
        } else {
            "none".into()
        }
    ]))
    .await?;
    m.send(json!(["set_property", "pause", false])).await?;
    m.send(json!(["loadfile", j.stream_url(&item), "replace"]))
        .await?;
    st.active = true;
    st.paused = false;
    st.pos = resume;
    st.dur = item.seconds();
    info!(kind = %item.kind, "jellyfin: playing");
    report(jf, "start", &item, resume, false).await;
    if let (Some(dir), Some(id)) = (media_dir, item.cover_id())
        && let Err(e) = save_cover(j, id, dir).await
    {
        warn!("jellyfin cover: {e}");
    }
    Ok(())
}

/// Quits mpv and reports the stop (when `jf` is given).
async fn stop(st: &mut State, mut m: Mpv, jf: Option<&Jellyfin>) {
    if let Some(cur) = st.current().cloned() {
        report(jf, "stopped", &cur, st.pos, false).await;
    }
    let _ = m.send(json!(["quit"])).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), m.child.wait()).await;
    let _ = m.child.kill().await;
    st.active = false;
    st.paused = false;
}

/// Playback reporting is telemetry: failures are logged, never surfaced.
async fn report(jf: Option<&Jellyfin>, what: &str, item: &JfItem, pos: f64, paused: bool) {
    if let Some(j) = jf
        && let Err(e) = j.report(what, &item.id, pos, paused).await
    {
        warn!(what, "jellyfin report: {e}");
    }
}

/// Pushes "now playing" (music only: the profile says "Listening now") to
/// every account that opted in. The audience is read from the cached
/// `w:jf_np` doc, so nothing is pushed to a hub where it is off or unknown.
/// Ephemeral state, like chat presence: sent directly, not through the outbox.
/// ponytail: no cover thumbnail (the web sends a 96 px data: URL); add one
/// with a base64 dep if the profile looks bare without it.
async fn presence(targets: Vec<(Account, Arc<Client<SessionAuth>>)>, st: &State) {
    let track = st.current().filter(|i| i.kind == "Audio").map(|i| {
        json!({
            "title": i.name,
            "artist": i.artist_line(),
            "album": i.album.clone().unwrap_or_default(),
            "cover": "",
        })
    });
    for (acct, c) in targets {
        if let Err(e) = c.push_now_playing(track.as_ref(), st.paused).await {
            warn!(account = %acct.channel, "now playing: {e}");
        }
    }
}

/// The accounts whose cached audience isn't off. Synchronous: a `&Store`
/// must not live across an await (it isn't `Sync`).
fn opted_in(clients: &Clients, store: &Store) -> Vec<(Account, Arc<Client<SessionAuth>>)> {
    let list = clients.borrow().clone();
    list.into_iter()
        .filter(|(acct, _)| {
            store
                .doc(acct, "w:jf_np")
                .ok()
                .flatten()
                .and_then(|(v, _)| serde_json::from_str::<Value>(&v).ok())
                .and_then(|v| v["audience"].as_str().map(|a| a != "off"))
                .unwrap_or(false)
        })
        .collect()
}

async fn save_cover(j: &Jellyfin, id: &str, dir: &Path) -> Result<(), String> {
    let path = crate::media::path_for(dir, &cover_key(id));
    if path.exists() {
        return Ok(());
    }
    let bytes = j
        .cover(id, COVER_PX, COVER_MAX)
        .await
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| e.to_string())
}

async fn all<F, Fut>(f: F) -> Result<Vec<JfItem>, ApiError>
where
    F: Fn(u32) -> Fut,
    Fut: std::future::Future<Output = Result<JfPage, ApiError>>,
{
    let mut out = Vec::new();
    loop {
        let p = f(out.len() as u32).await?;
        let n = p.items.len();
        out.extend(p.items);
        if n == 0 || out.len() as u32 >= p.total_record_count.min(LIST_MAX) {
            return Ok(out);
        }
    }
}

/// A library document: `albums`, `artists`, `playlists`, `favorites`,
/// `movies`, `shows`, or `<kind>:<arg>` for `artist` (its albums), `album`,
/// `playlist`, `series` (episodes), `mix`, `search`, `lyrics`.
async fn fetch(j: &Jellyfin, doc: &str) -> Result<Value, ApiError> {
    let items = |v: Vec<JfItem>| serde_json::to_value(v).unwrap_or_default();
    Ok(match doc.split_once(':') {
        None => match doc {
            "albums" => items(all(|s| j.albums(s, None)).await?),
            "artists" => items(all(|s| j.artists(s)).await?),
            "movies" => items(all(|s| j.videos("Movie", s)).await?),
            "shows" => items(all(|s| j.videos("Series", s)).await?),
            "playlists" => items(j.playlists().await?.items),
            "favorites" => items(j.favorites().await?.items),
            _ => return Err(ApiError::Invalid(format!("unknown document {doc:?}"))),
        },
        Some(("artist", id)) => items(all(|s| j.albums(s, Some(id))).await?),
        Some(("album", id)) => items(j.album_tracks(id).await?.items),
        Some(("playlist", id)) => items(j.playlist_items(id).await?.items),
        Some(("series", id)) => items(j.episodes(id).await?.items),
        Some(("mix", id)) => items(j.instant_mix(id).await?.items),
        Some(("search", q)) => items(j.search(q).await?),
        Some(("lyrics", id)) => serde_json::to_value(j.lyrics(id).await?).unwrap_or_default(),
        _ => return Err(ApiError::Invalid(format!("unknown document {doc:?}"))),
    })
}
