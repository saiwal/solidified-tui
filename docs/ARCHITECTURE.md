# Architecture

Requirements: `../tui-client-handoff.md`. Server facts: `API-ASSUMPTIONS.md`. Server workarounds: `SERVER-GAPS.md`. Pull, outbox and file-sync rules: `SYNC-DESIGN.md`.

## 1. Processes

```
              ┌──────────────── one binary: utsukta ────────────────┐
              │                                                     │
   user ──▶ utsukta tui ──────── IPC (JSON lines) ────▶ utsukta daemon ──▶ hub: /spa/*, /sse_bs, /dav/
              │  reads                                   │ writes        │
              │  writes outbox                           │ reads outbox  │
              └────────────▶  SQLite (WAL)  ◀────────────┘               │
                                                                         ▼
   utsukta login|sync|post|doctor|daemon install  (one-shots; same libraries, no IPC needed)
```

| Role | Network | DB access | Lifetime |
|---|---|---|---|
| `tui` | Never on render paths; only on explicit user action when the daemon is down (`sync now` runs the sync engine in-process) | read; write `outbox`, `drafts`, UI state | interactive |
| `daemon` | All background I/O: content pull, outbox flush, notification polling, DAV sync | read/write | always on, sleeps between timers/events |
| one-shots | as needed | read/write | short |

SQLite in WAL mode with `busy_timeout` is the only shared state. Each process holds one connection (the daemon a second one for DAV sync if needed). Writers keep transactions short; the TUI never holds a write transaction across an await.

Daemon single-instance: lock file in the data dir (`fs2`-style advisory lock via `std::fs::File::try_lock`, stable since 1.89) plus the IPC socket. A second `daemon` exits with a message.

## 2. Workspace

```
crates/
  solidified-api/     HTTP client, models, envelope decoder, AuthProvider, feature probing
  solidified-store/   schema + migrations, typed queries, outbox, cursors, FTS5
  solidified-sync/    pull/push engine, Transport trait, notification sources
  solidified-dav/     DAV protocol (reqwest + quick-xml) and three-way file sync
  solidified-render/  BBCode → ratatui Text, theme palettes
  utsukta/            clap entry point; tui, daemon, cli modules; IPC; OS glue
```

Dependency direction (no cycles, no upward edges):

```
utsukta ─▶ solidified-sync ─▶ solidified-api, solidified-render (text fingerprints for A3 lookups)
   │            └──────────▶ solidified-store
   ├──────▶ solidified-dav ─▶ solidified-api (AuthProvider, HTTP client), solidified-store
   └──────▶ solidified-render
```

- `solidified-api` has no TUI, OS, keyring or SQLite deps. It takes an `AuthProvider` and a base URL; `utsukta` supplies the keyring-backed implementation.
- `solidified-render` depends only on `ratatui-core` (types), `unicode-width` and `serde`/`toml`. No I/O; the built-in palettes are embedded (`themes.toml`).
- OS integration (keyring, notifications, service install, file watching, IPC transport) lives only in `utsukta`, so the libraries stay reusable.

## 3. Identity and keys

Every row and call is keyed by `account = (hub, channel)`: `hub` = normalized base URL (scheme + host + port, no trailing slash), `channel` = nick. Item identity is `uuid` (stable across the API); `mid` is stored for building `/spa/item/:mid` URLs (it may be a full URL, so it is percent-encoded per segment).

## 4. solidified-api

```rust
#[async_trait]   // or native async fn in traits; decided at implementation time
pub trait AuthProvider: Send + Sync {
    async fn headers(&self, acct: &Account) -> Result<HeaderMap>;   // cookie or bearer, + CSRF on writes
    async fn refresh(&self, acct: &Account) -> Result<()>;          // re-login / refresh token
}
```

- `SessionAuth` (now): `/spa/login` flow, cookie jar + credentials from a `SecretStore` passed in by the binary; CSRF token cached and re-fetched once on 403 "Invalid CSRF token"; re-login once on 401.
- `OAuth2Auth` (later, blocked on SERVER-GAPS G1): auth code + PKCE via a loopback listener on `127.0.0.1:0`.
- One `reqwest::Client` per process (rustls, gzip, HTTP/2 off unless measured to help), timeouts on every request.
- `decode<T>()` handles all four envelope shapes (API-ASSUMPTIONS §2); a top-level `error` is always an `ApiError`, whatever the status.
- `ApiError` classifies: `Network`, `Timeout`, `Auth`, `Csrf`, `RateLimited{retry_after}`, `Server(5xx)`, `Client(4xx, message)`, `Decode`. The outbox uses this classification to decide retry vs permanent failure.
- `Capabilities` per hub: probed (SERVER-GAPS G4) and cached in the store with a 24 h TTL; features are gated on it, never on version strings.

## 5. solidified-store

Hand-rolled migrations: `PRAGMA user_version` + ordered `&[&str]` SQL scripts run in one transaction. (No `refinery`: one table and a loop do the job.)

Core tables (columns abbreviated; all carry `hub, channel` unless noted):

| Table | Purpose |
|---|---|
| `accounts(hub, channel, display_name, added_at)` | known identities; secrets are **not** here |
| `items(uuid PK-with-account, mid, parent_uuid, thr_parent, created, edited, commented, mimetype, body, title, author_json, flags, counts…, viewer_state…, raw_json, fetched_at, local_state)` | posts and comments; `raw_json` kept so new fields need no migration |
| `items_fts` | FTS5 over `title, body_text, author_name` (contentless, rebuilt from items) |
| `streams(stream, uuid, position)` | which items belong to which view (network, hq, channel:<nick>) and in what order |
| `notifications(notify_id, …, seen)`, `notified(key, at)` | notification cache; `notified` dedupes desktop alerts across restarts |
| `chat_rooms`, `chat_messages(id, room, created, body, author_json)` | chat cache |
| `connections(abook_id, …)` | connections cache |
| `cursors(resource, value, updated_at)` | per-resource sync position (whatever form the hub supports) |
| `outbox(id, idempotency_key, kind, target, title, body, desired, depends_on, local_uuid, created_at, attempts, next_attempt_at, state, last_error, server_ref)` | queued writes (SYNC-DESIGN A2) |
| `drafts`, `ui_state` | TUI-local |
| `file_state(...)`, `file_roots(...)` | DAV sync state (handoff §8; detailed in SYNC-DESIGN) |
| `capabilities(hub, json, probed_at)` | feature probes |

Optimistic UI: an outbox write also inserts or updates the affected `items` row with `local_state = 'pending'`; the sync engine replaces it with the server row on success and marks `failed` on permanent error. Reads never block on the network.

Outbox states: `pending → sending → sent` | `→ retry_wait → sending` | `→ failed` (user: retry/discard) | `→ unknown` (response lost on a non-idempotent write; resolved by a lookup before any retry, see SERVER-GAPS G2). Nothing is deleted automatically except `sent` rows older than the retention window.

## 6. solidified-sync

- `PullEngine`: one function per resource (`network`, `hq`, `notifications`, `chat`, `connections`). Each reads its cursor, fetches via the best strategy the hub supports (window re-fetch today, `changed_since` when probed), writes rows and the cursor in one transaction, and returns a `Changes` summary that the daemon turns into IPC events and notifications.
- `OutboxFlusher`: picks due rows, sends, applies the result; exponential backoff with full jitter (base 2 s, cap 15 min); 408/429/5xx/network → retry; other 4xx → `failed`.
- `Transport` trait: `async fn next(&mut self) -> Result<Vec<Notification>>`, resolving when the hub's notifications changed. `PollingTransport` (30 s while a TUI is subscribed, 2 min idle, error backoff to 5 min) is the only implementation; a websocket one plugs in at the marked spot in `daemon.rs::load_sessions` once SERVER-GAPS G8 exists. The daemon runs one transport task per account (`tokio::spawn`, client shared via `Arc`) and receives its results over a channel.
- Health: online = last request outcome; while offline, probe `GET /spa/csrf` with backoff. OS network flags are only hints.

## 7. Daemon

Current-thread tokio runtime. A single `select!` loop over:
- transport events / poll timer → pull engine
- outbox due timer → flusher
- file watcher (debounced) and DAV rescan timer → DAV engine
- IPC accept / client messages
- retention timer (prune caches, `PRAGMA optimize`, occasional `VACUUM` when the free-page ratio is high)
- shutdown signal

DAV transfers run as bounded concurrent tasks (default 2) inside the same runtime; hashing large files uses `spawn_blocking`.

Notifications: `utsukta/src/notify.rs`. `plan()` (pure) applies the switches, quiet hours and coalescing (more than `max_individual` → one summary); `show()` is one blocking call run via `spawn_blocking`. On Linux/BSD it's a direct `org.freedesktop.Notifications.Notify` call over the zbus 4 that keyring already brings in (notify-rust would add a second zbus major, verified with `cargo tree`); on macOS/Windows it's `notify-rust`. A failing call logs once and disables alerts until restart. Clicking an alert does not open the TUI (documented limitation).

Service install (`daemon install|uninstall`, **not built yet**: deferred to delivery step 7 with packaging; run `utsukta daemon` by hand until then) writes and enables: systemd user unit (Linux), launchd agent plist (macOS), a Task Scheduler logon task (Windows). Templates are embedded with `include_str!`.

## 8. IPC

Unix domain socket `$XDG_RUNTIME_DIR/utsukta-<hash of data dir>.sock` (or `<data dir>/daemon.sock` without a runtime dir), mode 0600 / named pipe `\\.\pipe\utsukta-<user>` (Windows, **not built yet**: the TUI there reports "daemon not running"). Ops implemented: `ping`, `status`, `sync_now`, `flush`, `subscribe_events`, `fetch_thread {uuid}`, `confirm_deletes`, `chat_watch {hub, channel, room?}` (the daemon polls that room every 5 s while a TUI is subscribed; `{}` stops and leaves the room); events `status` and `changed`. Line-delimited JSON, one object per line, every message carries `"v":1`.

```
→ {"v":1,"id":1,"op":"ping"}                       ← {"v":1,"id":1,"ok":true}
→ {"v":1,"id":2,"op":"status"}                     ← {"v":1,"id":2,"ok":true,"data":{online, last_sync, outbox_depth, files:{…}}}
→ {"v":1,"id":3,"op":"sync_now","resource":"network"}
→ {"v":1,"id":4,"op":"subscribe_events"}           ← stream of {"v":1,"event":"changed","resource":"network"} …
```

Events say *what* changed, not the data; the TUI re-reads SQLite. Unknown ops get `{"ok":false,"error":"unsupported"}`, so old daemons and new TUIs degrade instead of breaking. Only the owning user can open the socket (0600 / pipe ACL).

## 9. TUI

- Current-thread tokio runtime; one event loop merging crossterm input, IPC events and a resize signal. Redraw only when state changes; no tick.
- State: one `App` struct holding the current view and a small cache of the visible rows; views query SQLite on navigation or on an IPC `changed` event for their resource.
- Rendering: `solidified-render::render` = tolerant BBCode parser (`parse.rs`: unclosed tags auto-close, stray closers stay text, raw tags like `[code]`/`[img]` unparsed) + width-aware layout (`layout.rs`: quote bars, hanging list indents, code blocks, numbered `[n]` links, media placeholders, spoiler/summary hidden until `v`). Tag coverage follows the SPA's `bbcode.ts`; unknown tags degrade to their content; `$…$` math stays as source text. The TUI caches rendered bodies by (uuid, edited, width, reveal), cleared on theme change.
- Links: `L` lists a post's numbered links, `1`–`9`/Enter open them via `xdg-open` / `open` / `rundll32 url.dll` with the URL as one argument (no shell), http/https/mailto only.
- Themes: `scripts/gen-themes.py` generates `crates/solidified-render/themes.toml` from the SPA's `src/styles/theme.css` (25 schemes) and the Stardate theme's palette; `terminal` (default) uses no colours. User palettes: `<config dir>/themes/<name>.toml`. Colour mode: truecolor (`COLORTERM`), else nearest xterm-256, `NO_COLOR` → modifiers only. `[ui] frame = "lcars"` draws the Stardate-style chrome (`tui/lcars.rs`) with any palette; it falls back to the plain frame below 60×12 and is the only thing that ticks (once a minute, for the stardate).
- Images: the **daemon** prefetches images of the 30 newest posts (≤10 per cycle, ≤5 MB each, 100 MB LRU cache in `<data>/media/`, atomic `.part`→rename, `.fail` markers retried after a day). Hub photos are fetched at Hubzilla's 640 px scale (`/photo/<id>-2`, `boot.php:287-290`); the session cookie is sent only to the hub's own origin. The **TUI** only reads the cache: `ratatui-image` (Kitty/Sixel/iTerm2, halfblocks fallback; no chafa, it's a C library) with the protocol queried before the input thread starts; only the shown post's images are decoded, bounded (≤4096 px a side, ≤32 MB allocation), resized to ≤14 rows at once and dropped on selection change. `[ui] images = false` disables both sides.
- Daemon down: header badge "daemon not running — `utsukta daemon install`"; writes still go to the outbox; `sync now` runs the engine in-process.

## 10. Secrets and config

- `SecretStore` in `utsukta` wraps `keyring`: entries `utsukta/<hub>/<channel>/{session,password}` (DAV uses the same two). Nothing secret in config, SQLite or logs; `tracing` fields carrying credentials or bodies are never recorded at `info` or above.
- Paths from `directories::ProjectDirs::from("", "", "utsukta")`: config `config.toml`, data `utsukta.db`, `media/`, `trash/`, logs under the data/state dir. Exact keys documented when the config struct exists.

## 11. Decisions taken

| Decision | Why | Revisit when |
|---|---|---|
| Session-cookie auth as the dev and current provider | `/spa/*` accepts nothing else (API-ASSUMPTIONS §3) | SERVER-GAPS G1 lands |
| Window re-fetch instead of deltas | no delta params exist | G3 lands (`Capabilities` switches strategy per hub) |
| Polling transport | no websocket exists | G8 / Go service exists |
| BBCode renderer, SPA's `bbcode.ts` as reference | bodies are raw BBCode | — |
| Hand-rolled migrations | a version pragma + loop is enough | migrations need branching |
| DAV reuses the `/spa` session, Basic auth as fallback | both verified live (API-ASSUMPTIONS §10a) | G9 |
| File change detection by `(getlastmodified, getcontentlength)` + full listings (Depth-1 walk; `infinity` is downgraded by the server); ETag kept only as stable remote id | ETags never change with content; no collection ETag/ctag (§10a) | SERVER-GAPS G10 |
| Remote treated as case-insensitive, names NFC-normalized | verified live (§10a) | G10 |

## 12. Not decided yet (needs live spikes)

- Whether TUI and daemon share one session or each log in (sharing is simpler; concurrent CSRF fetches on one session must be checked against `Csrf::generate()`, which reuses the existing token, so it looks safe).
- KaTeX delimiters in bodies (API-ASSUMPTIONS §5).
