//! MPRIS for the Jellyfin player (Linux/BSD), so the desktop's media keys and
//! player widgets drive it like any other player (ARCHITECTURE "Jellyfin player").
//!
//! The bus name is held only while something is queued, so an idle daemon shows
//! no player. Properties are read from the player's state (`watch`); controls are
//! sent as `PCmd::Ctl`, exactly like the TUI's keys.

use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::Value;
use solidified_api::jellyfin::JfItem;
use tokio::sync::{mpsc, watch};
use tracing::warn;
use zbus::zvariant::{ObjectPath, OwnedValue, Value as ZValue};

use crate::player::PCmd;

const PATH: &str = "/org/mpris/MediaPlayer2";

pub async fn serve(
    tx: mpsc::UnboundedSender<PCmd>,
    mut state: watch::Receiver<Value>,
    media_dir: Option<PathBuf>,
) {
    let mut conn: Option<zbus::Connection> = None;
    let mut last = (String::new(), Value::Null);
    loop {
        let v = state.borrow_and_update().clone();
        let has_queue = v["queue"].as_array().is_some_and(|q| !q.is_empty());
        if !has_queue {
            conn = None;
        } else if conn.is_none() {
            conn = connect(&tx, &state, &media_dir)
                .await
                .inspect_err(|e| warn!("mpris: {e}"))
                .ok();
            last = Default::default();
        }
        if let Some(c) = &conn {
            let now = (status(&v).to_owned(), current(&v));
            if now != last {
                if let Ok(i) = c.object_server().interface::<_, Player>(PATH).await {
                    let p = i.get().await;
                    let ctx = i.signal_context();
                    let _ = p.playback_status_changed(ctx).await;
                    let _ = p.metadata_changed(ctx).await;
                    let _ = p.can_go_next_changed(ctx).await;
                    let _ = p.can_go_previous_changed(ctx).await;
                }
                last = now;
            }
        }
        if state.changed().await.is_err() {
            return;
        }
    }
}

async fn connect(
    tx: &mpsc::UnboundedSender<PCmd>,
    state: &watch::Receiver<Value>,
    media_dir: &Option<PathBuf>,
) -> zbus::Result<zbus::Connection> {
    // `.instance<pid>`: two daemons (separate data dirs) don't fight over the name.
    let name = format!(
        "org.mpris.MediaPlayer2.solidified_tui.instance{}",
        std::process::id()
    );
    zbus::connection::Builder::session()?
        .name(name)?
        .serve_at(PATH, Root)?
        .serve_at(
            PATH,
            Player {
                tx: tx.clone(),
                state: state.clone(),
                media_dir: media_dir.clone(),
            },
        )?
        .build()
        .await
}

fn status(v: &Value) -> &'static str {
    match (v["active"].as_bool(), v["paused"].as_bool()) {
        (Some(true), Some(true)) => "Paused",
        (Some(true), _) => "Playing",
        _ => "Stopped",
    }
}

fn current(v: &Value) -> Value {
    v["queue"][v["index"].as_u64().unwrap_or(0) as usize].clone()
}

struct Root;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> &str {
        "solidified-tui (Jellyfin)"
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    tx: mpsc::UnboundedSender<PCmd>,
    state: watch::Receiver<Value>,
    media_dir: Option<PathBuf>,
}

impl Player {
    fn ctl(&self, c: &str) {
        let _ = self.tx.send(PCmd::Ctl(c.to_owned()));
    }
    fn get(&self, k: &str) -> Value {
        self.state.borrow()[k].clone()
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn next(&self) {
        self.ctl("next");
    }
    fn previous(&self) {
        self.ctl("prev");
    }
    fn pause(&self) {
        if status(&self.state.borrow()) == "Playing" {
            self.ctl("toggle");
        }
    }
    fn play(&self) {
        if status(&self.state.borrow()) != "Playing" {
            self.ctl("toggle");
        }
    }
    fn play_pause(&self) {
        self.ctl("toggle");
    }
    fn stop(&self) {
        self.ctl("stop");
    }
    /// `offset` in microseconds.
    fn seek(&self, offset: i64) {
        self.ctl(&format!("seek {}", offset as f64 / 1e6));
    }
    fn set_position(&self, _track: ObjectPath<'_>, pos: i64) {
        self.ctl(&format!("seekto {}", pos as f64 / 1e6));
    }
    fn open_uri(&self, _uri: &str) {}

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        status(&self.state.borrow())
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.get("volume").as_f64().unwrap_or(100.0) / 100.0
    }
    /// Microseconds.
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        (self.get("pos").as_f64().unwrap_or(0.0) * 1e6) as i64
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let (v, index) = {
            let s = self.state.borrow();
            (current(&s), s["index"].as_u64().unwrap_or(0))
        };
        let mut m = HashMap::new();
        let Ok(item) = serde_json::from_value::<JfItem>(v) else {
            return m;
        };
        let mut put = |k: &str, v: ZValue<'_>| {
            if let Ok(o) = OwnedValue::try_from(v) {
                m.insert(k.to_owned(), o);
            }
        };
        if let Ok(p) = ObjectPath::try_from(format!("/org/solidified_tui/track/{index}")) {
            put("mpris:trackid", p.into());
        }
        put("mpris:length", ((item.seconds() * 1e6) as i64).into());
        put("xesam:title", item.name.as_str().into());
        let artists = if item.artists.is_empty() {
            item.series_name.iter().cloned().collect()
        } else {
            item.artists.clone()
        };
        put("xesam:artist", artists.into());
        if let Some(a) = &item.album {
            put("xesam:album", a.as_str().into());
        }
        if let (Some(dir), Some(id)) = (&self.media_dir, item.cover_id()) {
            let p = crate::media::path_for(dir, &crate::player::cover_key(id));
            if p.exists() {
                put("mpris:artUrl", format!("file://{}", p.display()).into());
            }
        }
        m
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        let s = self.state.borrow();
        let len = s["queue"].as_array().map_or(0, Vec::len) as u64;
        s["index"].as_u64().unwrap_or(0) + 1 < len
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }
    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_and_current() {
        let v = json!({"active": true, "paused": false, "index": 1, "queue": [{"Id": "a"}, {"Id": "b"}]});
        assert_eq!(status(&v), "Playing");
        assert_eq!(current(&v)["Id"], "b");
        assert_eq!(status(&json!({"active": true, "paused": true})), "Paused");
        assert_eq!(status(&json!({"active": false})), "Stopped");
    }
}
