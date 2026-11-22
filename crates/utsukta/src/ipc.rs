//! TUI/CLI ↔ daemon protocol (ARCHITECTURE §8): line-delimited JSON over a Unix
//! socket, every message carrying `"v": 1`.
//!
//! Requests:  `{"v":1,"id":N,"op":"ping"|"status"|"sync_now"|"flush"|"subscribe_events"}`
//! Responses: `{"v":1,"id":N,"ok":true,"data":…}` or `{"v":1,"id":N,"ok":false,"error":"…"}`
//! Events (after `subscribe_events`): `{"v":1,"event":"changed"|"status",…}`
//!
//! ponytail: Unix only. Windows needs the same protocol over a named pipe
//! (`tokio::net::windows::named_pipe`); until then the TUI there reports "daemon not running".

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

pub const VERSION: u64 = 1;

/// Where the daemon for `data_dir` listens. In `$XDG_RUNTIME_DIR` when set (short,
/// per-user, cleared on logout), keyed by the data dir so separate data dirs get
/// separate daemons; otherwise inside the data dir.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(rt) => {
            let mut h = DefaultHasher::new();
            data_dir.hash(&mut h);
            PathBuf::from(rt).join(format!("utsukta-{:016x}.sock", h.finish()))
        }
        None => data_dir.join("daemon.sock"),
    }
}

#[cfg(unix)]
mod imp {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use serde_json::{Value, json};

    use super::VERSION;

    struct Conn {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    }

    impl Conn {
        fn open(socket: &Path) -> Result<Self> {
            let s = UnixStream::connect(socket).context("daemon not running")?;
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            Ok(Self {
                reader: BufReader::new(s.try_clone()?),
                writer: s,
            })
        }

        fn call(&mut self, op: &str) -> Result<Value> {
            let mut line = json!({"v": VERSION, "id": 1, "op": op}).to_string();
            line.push('\n');
            self.writer.write_all(line.as_bytes())?;
            loop {
                let mut buf = String::new();
                if self.reader.read_line(&mut buf)? == 0 {
                    bail!("daemon closed the connection");
                }
                let v: Value = serde_json::from_str(&buf).context("bad message from daemon")?;
                if v.get("event").is_some() {
                    continue;
                }
                if v["ok"] == true {
                    return Ok(v["data"].clone());
                }
                bail!("daemon: {}", v["error"].as_str().unwrap_or("error"));
            }
        }
    }

    pub fn call(socket: &Path, op: &str) -> Result<Value> {
        Conn::open(socket)?.call(op)
    }

    /// Subscribes, then calls `on_event(Some(event))` for every event from a
    /// background thread, and `on_event(None)` once when the daemon goes away.
    pub fn subscribe(
        socket: &Path,
        mut on_event: impl FnMut(Option<Value>) + Send + 'static,
    ) -> Result<()> {
        let mut conn = Conn::open(socket)?;
        conn.call("subscribe_events")?;
        conn.reader.get_ref().set_read_timeout(None)?;
        std::thread::spawn(move || {
            for line in conn.reader.lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    on_event(Some(v));
                }
            }
            on_event(None);
        });
        Ok(())
    }
}

#[cfg(not(unix))]
mod imp {
    use std::path::Path;

    use anyhow::{Result, bail};
    use serde_json::Value;

    pub fn call(_: &Path, _: &str) -> Result<Value> {
        bail!("the daemon is not supported on this platform yet")
    }

    pub fn subscribe(_: &Path, _: impl FnMut(Option<Value>) + Send + 'static) -> Result<()> {
        bail!("the daemon is not supported on this platform yet")
    }
}

/// One request/response round trip.
pub fn call(socket: &Path, op: &str) -> Result<Value> {
    imp::call(socket, op)
}

pub use imp::subscribe;
