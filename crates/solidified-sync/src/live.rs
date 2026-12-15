//! The hub's optional live layer: one websocket per account to the sidecar
//! (hubzilla-spa `src/docs/dev/en/3-data/live-protocol.md`). Events carry ids
//! only: the daemon reacts by fetching through `/spa/*` as it always does, so
//! this only makes the existing pulls happen sooner. Without a live layer
//! (`live_token` → `None`) it asks again every `OFF_RETRY` and the daemon keeps
//! polling at its usual pace.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use solidified_api::{AuthProvider, Client};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::Message;

/// Protocol version this client speaks (`Live::V`, `server.ts` `V`).
pub const V: u64 = 1;
/// How often to ask again on a hub without a live layer.
pub const OFF_RETRY: Duration = Duration::from_secs(300);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// How long a typing signal shows without a follow-up (the web's `TYPING_SHOWN_MS`).
pub const TYPING_SHOWN: Duration = Duration::from_secs(5);
/// Frame ids remembered for dedupe (delivery is at least once).
const SEEN: usize = 500;

/// What the daemon asks of the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveCmd {
    /// Watch this chat room (`room:<id>`), or none.
    Room(Option<i64>),
    /// We are typing in the watched room (or stopped: a message was sent).
    Typing(bool),
}

/// What the socket tells the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    /// The socket opened (true) or closed (false).
    Open(bool),
    /// Something changed: `kind` is the frame type (`chat`, `presence`, `dm`,
    /// `notify`, `chat_remote`), `data` its ids.
    Changed {
        topic: String,
        kind: String,
        data: Value,
    },
    /// The room the socket now watches (`None`: none, or not let in). While it
    /// watches one, the room's events say when to fetch.
    Joined(Option<i64>),
    /// Who is typing in the watched room now (xchan hashes; empty: nobody).
    Typing { room: i64, hashes: Vec<String> },
}

fn topics(hash: &str, room: Option<i64>) -> Vec<String> {
    let mut t = vec![format!("user:{hash}")];
    t.extend(room.map(|r| format!("room:{r}")));
    t
}

/// The socket URL for a token (`?token=`, as `lib/live.ts` connects).
fn socket_url(url: &str, token: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}token={token}")
}

/// Frame bookkeeping, apart from the socket so it can be tested alone.
#[derive(Default)]
struct State {
    seen: VecDeque<String>,
    /// The watched room's typers: hash → until.
    typing: HashMap<String, Instant>,
}

impl State {
    /// One received frame → the event to report, if any. `me`: our own hash
    /// (our own signals come back from other tabs of ours; never show them).
    fn frame(&mut self, raw: &str, me: &str, room: Option<i64>, now: Instant) -> Option<LiveEvent> {
        let f: Value = serde_json::from_str(raw).ok()?;
        if f["v"].as_u64() != Some(V) {
            return None;
        }
        if let Some(id) = f["id"].as_str() {
            if self.seen.iter().any(|s| s == id) {
                return None;
            }
            if self.seen.len() == SEEN {
                self.seen.pop_front();
            }
            self.seen.push_back(id.to_owned());
        }
        let kind = f["type"].as_str()?;
        let topic = f["topic"].as_str().unwrap_or_default();
        match kind {
            "hello" | "subscribed" | "error" => None,
            "signal" => {
                let room = room?;
                let from = f["from"].as_str()?;
                if topic != format!("room:{room}") || from == me {
                    return None;
                }
                let on = f["data"]["typing"].as_bool()?;
                let changed = if on {
                    self.typing
                        .insert(from.to_owned(), now + TYPING_SHOWN)
                        .is_none()
                } else {
                    self.typing.remove(from).is_some()
                };
                changed.then(|| self.typers(room))
            }
            _ => Some(LiveEvent::Changed {
                topic: topic.to_owned(),
                kind: kind.to_owned(),
                data: f["data"].clone(),
            }),
        }
    }

    /// Drops expired typers; the event to report if any were.
    fn expire(&mut self, room: Option<i64>, now: Instant) -> Option<LiveEvent> {
        let before = self.typing.len();
        self.typing.retain(|_, until| *until > now);
        if self.typing.len() == before {
            return None;
        }
        Some(self.typers(room?))
    }

    fn typers(&self, room: i64) -> LiveEvent {
        let mut hashes: Vec<String> = self.typing.keys().cloned().collect();
        hashes.sort();
        LiveEvent::Typing { room, hashes }
    }

    fn next_expiry(&self) -> Option<Instant> {
        self.typing.values().min().copied()
    }
}

/// Runs one account's live socket until `cmds` closes. `open` mirrors whether
/// the socket is up, for the pollers to slow down.
pub async fn run<A: AuthProvider>(
    client: Arc<Client<A>>,
    mut cmds: UnboundedReceiver<LiveCmd>,
    events: impl Fn(LiveEvent) + Send,
    open: Arc<AtomicBool>,
) {
    let mut room: Option<i64> = None;
    let mut hash = String::new();
    let mut backoff = Duration::ZERO;
    // Waits `d` while still taking room changes; false: the daemon is gone.
    macro_rules! wait {
        ($d:expr) => {{
            let until = Instant::now() + $d;
            loop {
                tokio::select! {
                    _ = sleep_until(until) => break true,
                    c = cmds.recv() => match c {
                        Some(LiveCmd::Room(r)) => room = r,
                        Some(LiveCmd::Typing(_)) => {}
                        None => break false,
                    },
                }
            }
        }};
    }
    let fail = |b: &mut Duration| {
        *b = (*b * 2).clamp(Duration::from_secs(5), BACKOFF_MAX);
        *b
    };
    loop {
        if hash.is_empty() {
            match client.channel_hash().await {
                Ok(h) => hash = h,
                Err(_) => {
                    if !wait!(fail(&mut backoff)) {
                        return;
                    }
                    continue;
                }
            }
        }
        let tok = match client.live_token(&topics(&hash, room)).await {
            Ok(Some(t)) if t.v as u64 == V => t,
            // Off, no sidecar, an older hub or another protocol version.
            Ok(_) => {
                if !wait!(OFF_RETRY) {
                    return;
                }
                continue;
            }
            Err(_) => {
                if !wait!(fail(&mut backoff)) {
                    return;
                }
                continue;
            }
        };
        let ws = match tokio_tungstenite::connect_async(socket_url(&tok.url, &tok.token)).await {
            Ok((ws, _)) => ws,
            Err(_) => {
                if !wait!(fail(&mut backoff)) {
                    return;
                }
                continue;
            }
        };
        let (mut tx, mut rx) = ws.split();
        let mut st = State::default();
        let mut joined = room.filter(|r| tok.topics.contains(&format!("room:{r}")));
        open.store(true, Ordering::Relaxed);
        events(LiveEvent::Open(true));
        events(LiveEvent::Joined(joined));
        // ponytail: a dropped socket is noticed by the read failing (Bun pings
        // every 120 s idle); no client-side ping timer.
        let gone = loop {
            let expiry = st.next_expiry();
            tokio::select! {
                m = rx.next() => match m {
                    Some(Ok(Message::Text(t))) => {
                        backoff = Duration::ZERO;
                        if let Some(e) = st.frame(&t, &hash, joined, Instant::now()) {
                            events(e);
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break false,
                    Some(Ok(_)) => {}
                },
                _ = async { sleep_until(expiry.unwrap_or_else(Instant::now)).await }, if expiry.is_some() => {
                    if let Some(e) = st.expire(joined, Instant::now()) {
                        events(e);
                    }
                }
                c = cmds.recv() => match c {
                    None => break true,
                    Some(LiveCmd::Room(r)) if r == room => {}
                    Some(LiveCmd::Room(r)) => {
                        room = r;
                        if let Some(old) = joined.take() {
                            st.typing.clear();
                            events(LiveEvent::Typing { room: old, hashes: vec![] });
                            events(LiveEvent::Joined(None));
                            let f = json!({"type": "unsub", "topic": format!("room:{old}")});
                            if tx.send(Message::text(f.to_string())).await.is_err() {
                                break false;
                            }
                        }
                        if let Some(r) = r {
                            // A fresh token for the room, for the same observer.
                            let t = format!("room:{r}");
                            match client.live_token(std::slice::from_ref(&t)).await {
                                Ok(Some(k)) if k.topics.contains(&t) => {
                                    let f = json!({"type": "sub", "token": k.token});
                                    if tx.send(Message::text(f.to_string())).await.is_err() {
                                        break false;
                                    }
                                    joined = Some(r);
                                    events(LiveEvent::Joined(joined));
                                }
                                // Not allowed in, or the layer went away: poll as before.
                                _ => {}
                            }
                        }
                    }
                    Some(LiveCmd::Typing(on)) => {
                        if let Some(r) = joined {
                            let f = json!({"type": "signal", "topic": format!("room:{r}"), "data": {"typing": on}});
                            if tx.send(Message::text(f.to_string())).await.is_err() {
                                break false;
                            }
                        }
                    }
                },
            }
        };
        open.store(false, Ordering::Relaxed);
        events(LiveEvent::Open(false));
        if gone || !wait!(fail(&mut backoff)) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(v: Value) -> String {
        v.to_string()
    }

    #[test]
    fn frames_dedupe_and_route() {
        let mut st = State::default();
        let now = Instant::now();
        let chat = f(json!({"v":1,"type":"chat","id":"a","topic":"room:7","data":{"room":7}}));
        assert_eq!(
            st.frame(&chat, "me", Some(7), now),
            Some(LiveEvent::Changed {
                topic: "room:7".into(),
                kind: "chat".into(),
                data: json!({"room": 7})
            })
        );
        assert_eq!(st.frame(&chat, "me", Some(7), now), None, "same id twice");
        let hello = f(json!({"v":1,"type":"hello","id":"h","topics":[]}));
        assert_eq!(st.frame(&hello, "me", None, now), None);
        let v2 = f(json!({"v":2,"type":"chat","id":"b","topic":"room:7"}));
        assert_eq!(st.frame(&v2, "me", Some(7), now), None, "unknown version");
        assert_eq!(st.frame("not json", "me", None, now), None);
    }

    #[test]
    fn typing_shows_then_expires() {
        let mut st = State::default();
        let now = Instant::now();
        let sig = |id: &str, from: &str, on: bool| {
            f(
                json!({"v":1,"type":"signal","id":id,"topic":"room:7","from":from,"data":{"typing":on}}),
            )
        };
        assert_eq!(
            st.frame(&sig("1", "me", true), "me", Some(7), now),
            None,
            "own"
        );
        assert_eq!(
            st.frame(&sig("2", "bob", true), "me", None, now),
            None,
            "no room watched"
        );
        assert_eq!(
            st.frame(&sig("3", "bob", true), "me", Some(7), now),
            Some(LiveEvent::Typing {
                room: 7,
                hashes: vec!["bob".into()]
            })
        );
        assert_eq!(
            st.frame(&sig("4", "bob", true), "me", Some(7), now),
            None,
            "still typing"
        );
        assert_eq!(st.next_expiry(), Some(now + TYPING_SHOWN));
        assert_eq!(st.expire(Some(7), now + Duration::from_secs(1)), None);
        assert_eq!(
            st.expire(Some(7), now + TYPING_SHOWN),
            Some(LiveEvent::Typing {
                room: 7,
                hashes: vec![]
            })
        );
        st.frame(&sig("5", "amy", true), "me", Some(7), now);
        assert_eq!(
            st.frame(&sig("6", "amy", false), "me", Some(7), now),
            Some(LiveEvent::Typing {
                room: 7,
                hashes: vec![]
            }),
            "stopped (sent a message)"
        );
    }

    #[test]
    fn urls_and_topics() {
        assert_eq!(socket_url("wss://h/live", "t.s"), "wss://h/live?token=t.s");
        assert_eq!(
            socket_url("wss://h/live?x=1", "t"),
            "wss://h/live?x=1&token=t"
        );
        assert_eq!(topics("ab", Some(3)), vec!["user:ab", "room:3"]);
        assert_eq!(topics("ab", None), vec!["user:ab"]);
    }
}
