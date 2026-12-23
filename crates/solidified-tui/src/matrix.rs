//! Matrix, daemon side (ARCHITECTURE "Matrix"). The SDK runs only in the
//! worker process (`crate::mxworker`); this task decides when it runs and
//! keeps what it publishes in `hub_docs` under [`doc_account`] (keys
//! `mx:rooms`, `mx:room:<id>`), so the TUI reads Matrix like everything else.
//!
//! The worker runs while the TUI shows the Matrix tab, while `mx_send` rows
//! are due, and for one sync every [`POLL`] (desktop alerts). Otherwise there
//! is no Matrix code in memory.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use solidified_store::{Account, OutboxKind, Store};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{info, warn};

use crate::config::NotifyConfig;
use crate::notify::{self, Alert};

pub enum MCmd {
    /// The TUI's Matrix tab, `{"room": id|null, "limit": N}` (the list, or a
    /// room's newest N events); `None` closed.
    Watch(Option<Value>),
    /// Download an image for the viewer: `{"key", "source", "size"}`.
    Media(Value),
    /// A message was queued.
    Flush,
    /// `mx login` / `mx logout` / `mx recover`: stop the worker, re-read the keyring.
    Reload,
}

/// Where Matrix documents and queued messages live (not a hub account).
pub fn doc_account() -> Account {
    Account {
        hub: "matrix".into(),
        channel: "me".into(),
    }
}

/// How often the worker wakes for alerts while the tab is closed.
/// ponytail: fixed; a `[notifications] matrix_every` key if 2 min is wrong for someone.
const POLL: Duration = Duration::from_secs(120);
/// Wait after the worker failed or exited unexpectedly.
const BACKOFF: Duration = Duration::from_secs(30);

struct Worker {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// Outbox rows handed to it, not answered yet.
    sending: HashSet<i64>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// This binary. After an upgrade or rebuild while the daemon runs, Linux
/// reports `<path> (deleted)`; the new binary is at `<path>`.
fn exe() -> std::io::Result<PathBuf> {
    let p = std::env::current_exe()?;
    Ok(p.to_str()
        .and_then(|s| s.strip_suffix(" (deleted)"))
        .map_or(p.clone(), PathBuf::from))
}

async fn spawn(data_dir: &std::path::Path, since: u64) -> anyhow::Result<Worker> {
    let mut child = tokio::process::Command::new(exe()?)
        .args(["matrix-worker", "--since", &since.to_string()])
        .env("SOLIDIFIED_TUI_DATA_DIR", data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    Ok(Worker {
        child,
        stdin,
        lines: BufReader::new(stdout).lines(),
        sending: HashSet::new(),
    })
}

/// `{"op": name, …fields}`.
fn op(name: &str, fields: &Value) -> Value {
    let mut v = json!({ "op": name });
    if let (Some(o), Some(f)) = (v.as_object_mut(), fields.as_object()) {
        o.extend(f.clone());
    }
    v
}

async fn tell(w: &mut Worker, v: Value) -> bool {
    w.stdin
        .write_all((v.to_string() + "\n").as_bytes())
        .await
        .is_ok()
}

/// The new rooms list, keeping the last activity of rooms this sync didn't
/// mention (the worker only knows what it saw), sorted invites first, then
/// most recent.
fn merge_rooms(old: Option<&str>, mut new: Vec<Value>) -> Vec<Value> {
    let old: Vec<Value> = old
        .and_then(|o| serde_json::from_str(o).ok())
        .unwrap_or_default();
    for r in &mut new {
        if r["ts"].is_null()
            && let Some(o) = old.iter().find(|o| o["id"] == r["id"])
        {
            r["ts"] = o["ts"].clone();
        }
    }
    new.sort_by_key(|r| {
        (
            r["invite"] != true,
            std::cmp::Reverse(r["ts"].as_u64().unwrap_or(0)),
        )
    });
    new
}

/// When the loop has something to do by itself. `None`: only a command or the
/// worker's output matters. A time that stays in the past would spin the loop,
/// so signed out (nothing may start a worker) and a running worker (it syncs by
/// itself) must not wait for `next_poll`.
fn wake_at(
    signed_in: bool,
    running: bool,
    queued: Option<Instant>,
    next_poll: Instant,
    retry_at: Instant,
) -> Option<Instant> {
    match (signed_in, running) {
        (false, _) => None,
        (true, true) => queued,
        (true, false) => Some(queued.map_or(next_poll, |q| q.min(next_poll)).max(retry_at)),
    }
}

pub async fn run(
    data_dir: PathBuf,
    mut rx: mpsc::UnboundedReceiver<MCmd>,
    events: broadcast::Sender<String>,
    state_tx: watch::Sender<Value>,
    cfg: NotifyConfig,
) {
    let mut store = match Store::open(&data_dir.join("solidified-tui.db")) {
        Ok(s) => s,
        Err(e) => {
            warn!("matrix: cannot open the store: {e}");
            return;
        }
    };
    let acct = doc_account();
    let changed = || {
        let _ = events.send(json!({"v": 1, "event": "changed", "resource": "matrix"}).to_string());
    };
    // `None`: read the keyring again; `Some(None)`: signed out.
    let mut signed_in = None::<Option<String>>;
    let mut worker: Option<Worker> = None;
    let mut watching: Option<Value> = None;
    // Images asked for while no worker ran: sent when one starts.
    let mut media: Vec<Value> = Vec::new();
    let mut next_poll = Instant::now();
    // No worker before this after one failed (else a broken setup respawns in a loop).
    let mut retry_at = Instant::now();
    let mut error: Option<String> = None;
    let mut broken = false;

    loop {
        if signed_in.is_none() {
            let d = data_dir.clone();
            let user = tokio::task::spawn_blocking(move || crate::mxworker::user(&d))
                .await
                .unwrap_or(None);
            // Signed out, or in as someone else: the old rooms go.
            let prev = store.doc(&acct, "mx:user").ok().flatten().map(|d| d.0);
            if prev.as_deref() != user.as_deref() {
                let _ = store.forget_docs(&acct, "mx:");
                if let Some(u) = &user {
                    let _ = store.put_doc(&acct, "mx:user", u);
                }
            }
            state_tx
                .send_replace(json!({"signed_in": user.is_some(), "user": user, "error": error}));
            signed_in = Some(user);
            changed();
        }
        let on = matches!(signed_in, Some(Some(_)));
        let user = signed_in.clone().flatten();
        let due = store
            .due(&acct, crate::daemon::unix_now())
            .unwrap_or_default();
        let want = on
            && Instant::now() >= retry_at
            && (watching.is_some() || !due.is_empty() || Instant::now() >= next_poll);
        if want && worker.is_none() {
            let since = store
                .doc(&acct, "mx:last_sync")
                .ok()
                .flatten()
                .and_then(|(v, _)| v.parse().ok())
                .unwrap_or_else(now_ms);
            match spawn(&data_dir, since).await {
                Ok(mut w) => {
                    if let Some(watch) = &watching {
                        tell(&mut w, op("watch", watch)).await;
                    }
                    for m in media.drain(..) {
                        tell(&mut w, op("media", &m)).await;
                    }
                    worker = Some(w);
                }
                Err(e) => {
                    warn!("matrix: cannot start the worker: {e}");
                    retry_at = Instant::now() + BACKOFF;
                }
            }
        }
        if let Some(w) = &mut worker {
            for r in due.iter().filter(|r| r.kind == OutboxKind::MxSend) {
                if store.claim(r.id).unwrap_or(false) {
                    w.sending.insert(r.id);
                    let msg = json!({"op": "send", "id": r.id, "txn": r.idempotency_key,
                                     "room": r.target, "body": r.body, "rel": r.title});
                    tell(w, msg).await;
                }
            }
        }
        let queued = store.next_due(&acct).ok().flatten().map(|t| {
            Instant::now()
                + Duration::from_secs(t.saturating_sub(crate::daemon::unix_now()).max(0) as u64)
        });
        let wake = wake_at(on, worker.is_some(), queued, next_poll, retry_at);

        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => return,
                Some(MCmd::Watch(w)) => {
                    if let (Some(wk), Some(watch)) = (&mut worker, &w)
                        && watching.as_ref() != Some(watch)
                    {
                        tell(wk, op("watch", watch)).await;
                    }
                    watching = w;
                }
                Some(MCmd::Media(m)) => match &mut worker {
                    Some(wk) => {
                        tell(wk, op("media", &m)).await;
                    }
                    None => media.push(m),
                },
                Some(MCmd::Flush) => {}
                Some(MCmd::Reload) => {
                    worker = None;
                    retry_at = Instant::now();
                    signed_in = None;
                    error = None;
                    next_poll = Instant::now();
                }
            },
            line = async { worker.as_mut().expect("guarded").lines.next_line().await }, if worker.is_some() => {
                let Ok(Some(line)) = line else {
                    // Exited (or crashed): what it was sending goes back in the queue.
                    if let Some(mut w) = worker.take() {
                        for id in w.sending.drain() {
                            let _ = store.set_retry(id, crate::daemon::unix_now() + 10, "Matrix worker exited");
                        }
                        let status = w.child.wait().await;
                        info!("matrix worker exited: {status:?}");
                    }
                    retry_at = Instant::now() + BACKOFF;
                    continue;
                };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if let Some(doc) = v["doc"].as_str() {
                    let key = format!("mx:{doc}");
                    let value = if doc == "rooms" {
                        let old = store.doc(&acct, &key).ok().flatten();
                        let new = v["value"].as_array().cloned().unwrap_or_default();
                        Value::Array(merge_rooms(old.as_ref().map(|o| o.0.as_str()), new))
                    } else {
                        v["value"].clone()
                    };
                    let _ = store.put_doc(&acct, &key, &value.to_string());
                    changed();
                } else if v["media"].is_string() {
                    let _ = events.send(json!({"v": 1, "event": "changed", "resource": "media"}).to_string());
                } else if v["synced"] == true {
                    let _ = store.put_doc(&acct, "mx:last_sync", &now_ms().to_string());
                    next_poll = Instant::now() + POLL;
                    if error.take().is_some() {
                        state_tx.send_replace(json!({"signed_in": true, "user": user, "error": null}));
                        changed();
                    }
                    if events.receiver_count() == 0 {
                        watching = None;
                    }
                    let idle = worker.as_ref().is_some_and(|w| w.sending.is_empty());
                    if watching.is_none() && idle && store.next_due(&acct).ok().flatten().is_none() {
                        // Closing stdin ends it; kill_on_drop is the backstop.
                        if let Some(mut w) = worker.take() {
                            drop(w.stdin);
                            let _ = tokio::time::timeout(Duration::from_secs(5), w.child.wait()).await;
                        }
                    }
                } else if let Some(id) = v["sent"].as_i64() {
                    if let Some(w) = &mut worker { w.sending.remove(&id); }
                    let _ = store.finish_simple(id);
                    changed();
                } else if let Some(id) = v["failed"].as_i64() {
                    if let Some(w) = &mut worker { w.sending.remove(&id); }
                    let err = v["error"].as_str().unwrap_or("error");
                    if v["retry"] == true {
                        let _ = store.set_retry(id, crate::daemon::unix_now() + 30, err);
                    } else {
                        let _ = store.set_failed(id, err);
                        alert(&cfg, &mut broken, Alert {
                            summary: "Couldn't send your Matrix message".into(),
                            body: err.to_owned(),
                        }).await;
                    }
                    changed();
                } else if v["alert"].is_object() {
                    let a = &v["alert"];
                    if cfg.matrix {
                        alert(&cfg, &mut broken, Alert {
                            summary: a["room"].as_str().unwrap_or("Matrix").to_owned(),
                            body: format!("{}: {}", a["sender"].as_str().unwrap_or(""), a["body"].as_str().unwrap_or("")),
                        }).await;
                    }
                } else if let Some(l) = v["log"].as_str() {
                    warn!("matrix worker: {l}");
                } else if let Some(e) = v["fatal"].as_str() {
                    warn!("matrix: {e}");
                    error = Some(e.to_owned());
                    state_tx.send_replace(json!({"signed_in": on, "user": user, "error": e}));
                    changed();
                    retry_at = Instant::now() + BACKOFF;
                }
            },
            _ = async { tokio::time::sleep_until(wake.unwrap_or_else(Instant::now).into()).await }, if wake.is_some() => {}
        }
    }
}

async fn alert(cfg: &NotifyConfig, broken: &mut bool, a: Alert) {
    let shown = notify::plan(cfg, &[a], chrono::Local::now().time());
    info!(shown = shown.len(), "matrix alert");
    if *broken || shown.is_empty() {
        return;
    }
    // Blocking D-Bus call: off the async thread (see `notify`).
    let r = tokio::task::spawn_blocking(move || shown.iter().try_for_each(notify::show)).await;
    if let Ok(Err(e)) = r {
        warn!("desktop notifications unavailable: {e}");
        *broken = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_waits_for_a_time_that_stays_in_the_past() {
        let now = Instant::now();
        let (past, soon, later) = (now, now + BACKOFF, now + POLL);
        // Signed out: `next_poll` never moves, so it must not be waited for.
        assert_eq!(wake_at(false, false, None, past, past), None);
        assert_eq!(wake_at(false, false, Some(past), past, past), None);
        // Running: only a queued message's retry, not the overdue poll.
        assert_eq!(wake_at(true, true, None, past, past), None);
        assert_eq!(wake_at(true, true, Some(soon), past, past), Some(soon));
        // Not running: the next poll or message, but never before `retry_at`.
        assert_eq!(wake_at(true, false, None, later, past), Some(later));
        assert_eq!(wake_at(true, false, Some(soon), later, past), Some(soon));
        assert_eq!(wake_at(true, false, Some(past), later, soon), Some(soon));
    }

    #[test]
    fn rooms_keep_their_last_activity_and_sort_recent_first() {
        let old = json!([{"id": "!a", "ts": 100}, {"id": "!b", "ts": 300}]).to_string();
        let new = vec![
            json!({"id": "!a", "ts": null}),
            json!({"id": "!b", "ts": null}),
            json!({"id": "!c", "ts": 200}),
            json!({"id": "!i", "ts": null, "invite": true}),
        ];
        let ids: Vec<String> = merge_rooms(Some(&old), new)
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["!i", "!b", "!c", "!a"]);
    }
}
