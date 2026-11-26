# Handover Prompt: Solidified TUI (Rust, offline-first, WebDAV file sync)

You are a senior Rust engineer building a cross-platform terminal application that is a client for the Hubzilla-Solidified SPA API. Read this whole document before writing code. Where this document makes an assumption about the server, **verify it against the repository first** and report mismatches instead of guessing.

Repository (server + SPA): https://github.com/saiwal/Hubzilla-Solidified-Source, also accessible at /home/acad/Documents/Projects/Hubzilla/hubzilla-spa 
Tip: `raw.githubusercontent.com` URLs are more reliable than `github.com` blob/tree URLs for reading files.

---

## 1. Goal

A desktop terminal app (Linux, macOS, Windows) that talks to the SPA's own API (`/spa/*`, PHP layer in `src/Api/`, namespace `Theme\Solidified\Api`, dispatched by `Router.php`, responses wrapped by `Response.php`) and integrates natively with the device:

- **Offline-capable**: everything readable offline; writes queue and sync when online.
- **Notifications**: native OS notifications even when the UI is not open.
- **File sync**: two-way sync of a local folder with the channel's files over **WebDAV** (decided; do not invent a custom file protocol).
- **Low resource usage**: this is the top priority and a hard design constraint, not a nice-to-have.
- Pretty, themeable, inline images in the terminal.

## 2. Non-negotiable constraints

1. Rust, stable toolchain, edition 2021 or newer.
2. No OpenSSL: use `rustls` everywhere. The binary must cross-compile and ship statically where possible.
3. Resource budget (measure and enforce in CI or a documented benchmark script):
   - TUI process: under 30 MB RSS typical, idle CPU near 0%.
   - Daemon process: under 10 MB RSS idle, wakes only on timer, socket, or file event.
4. TUI never performs implicit network I/O on render paths. It reads SQLite and writes to an outbox. Network happens in the daemon or on explicit user action.
5. Release profile: `opt-level = "s"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = true`.
6. Secrets (tokens, WebDAV credentials) go in the OS keyring (`keyring` crate), never in config files or SQLite.
7. Every network write is idempotent from the client's point of view (client-generated idempotency key stored in the outbox).
8. Do not modify server code in this task except where Section 12 explicitly lists server gaps; for those, write a separate proposal document, not code.

## 3. Architecture

One binary, subcommands, two long-running roles sharing one SQLite database:

```
solidified-tui (single binary)
├─ solidified-tui tui       ratatui UI. Reads SQLite, writes outbox, talks to daemon over IPC.
├─ solidified-tui daemon    Sync + notifications + file sync. Always on, tiny.
└─ solidified-tui <cmd>     CLI one-shots: login, logout, sync, post, daemon install/uninstall, doctor.

shared: SQLite (WAL) + local IPC (unix domain socket on Unix, named pipe on Windows)
```

Rationale: notifications and sync must work when the UI is closed, and a resident TUI that polls wastes memory. The daemon is registered as a systemd user unit (Linux), a launchd agent (macOS), and a per-user startup task (Windows). `solidified-tui daemon install` writes and enables the right one; `uninstall` reverses it.

The TUI must still work fully (read-only, plus outbox queueing) if the daemon is not running, and should show a clear "daemon not running" indicator with a hint to start or install it.

### IPC
Small line-delimited JSON protocol over the local socket/pipe. Needed messages: `ping`, `sync_now`, `status` (online/offline, last sync, outbox depth, file-sync state), `subscribe_events` (daemon pushes "new content / notification count changed / file conflict" so the TUI can refresh without polling). Keep it versioned.

## 4. Workspace layout

```
Cargo.toml                 (workspace)
crates/
  solidified-api/          typed HTTP client, models, auth, version gating
  solidified-store/        SQLite schema, migrations, outbox, cursors, FTS5 search
  solidified-sync/         pull/push engine for content
  solidified-dav/          WebDAV client + file-sync engine (own crate, see Section 8)
  solidified-render/       BBCode (and/or HTML) -> ratatui text, theme palettes
  solidified-tui/                 binary: tui | daemon | cli, IPC, packaging glue
docs/
  ARCHITECTURE.md  API-ASSUMPTIONS.md  SERVER-GAPS.md  SYNC-DESIGN.md
```

`solidified-api` must have no TUI or OS dependencies so it can be reused by other companion apps (part of a wider plan to move toward a Rust codebase).

## 5. Dependencies (starting point; justify any additions)

| Concern | Crate |
|---|---|
| TUI | `ratatui`, `crossterm` |
| Inline images | `ratatui-image` (Kitty, Sixel, iTerm2, halfblocks fallback) |
| Image decode/resize | `image`, `fast_image_resize` |
| Async | `tokio` (current-thread runtime in the TUI; small multi-thread or current-thread in daemon) |
| HTTP | `reqwest` (rustls, no default OpenSSL features), `serde`, `serde_json` |
| WebSocket | `tokio-tungstenite` (rustls) |
| Store | `rusqlite` (bundled, FTS5), `refinery` or hand-rolled migrations |
| Notifications | `notify-rust` |
| File watching | `notify`, `notify-debouncer-full` |
| Hashing | `blake3` |
| XML (WebDAV) | `quick-xml` |
| Secrets | `keyring` |
| Config/paths | `serde`, `toml`, `directories` |
| CLI | `clap` |
| Logging | `tracing`, `tracing-subscriber` (file output for the daemon) |
| Errors | `thiserror` (libs), `anyhow` (binary) |

## 6. Before any code: discovery (deliverable 0)

Read the repo and produce `docs/API-ASSUMPTIONS.md` answering, with file paths and line references:

1. Full list of `/spa/*` endpoints relevant to: auth, stream/feed, post/comment/like, notifications, chat, channels/connections, profile, `Manifest.php`.
2. Response envelope (`Response.php`), pagination style, error shape.
3. Auth currently supported in `Auth.php`. Plan is to use **Hubzilla's own OAuth2** (not a new bearer table); auth may be stubbed behind a trait at first (see Section 7) but the design must anticipate OAuth2 with a loopback or device-code flow.
4. What `Manifest.php` returns and whether it carries an API/schema version.
5. Content format returned for post bodies: **BBCode or rendered HTML or both**. This decides the renderer. Hubzilla-specific BBCode tags in play: `[zrl]`, `[zmg]`, `[nobb]`, `[summary]`, plus KaTeX math. Check how the web SPA handles them (`@bbob/*`).
6. Whether endpoints support delta fetching (`since`, cursor, `after_id`, `updated_since`) and whether deletions are observable (tombstones).
7. Whether write endpoints accept an idempotency key or dedupe in any way.
8. Realtime: whether a websocket exists today. A separate Go websocket service is planned in a Docker Compose stack (`saiwal/hubzilla-docker`); the client must support websocket push when available and fall back to polling otherwise. Make the transport a trait.
9. Notification data: how unseen counts and notification items are exposed.
10. Where Hubzilla's WebDAV is exposed for a channel (typically under `/dav/<channel>/` and `/cloud/<channel>/`) and which auth it accepts (see Section 8).

Do not proceed past this step on a point that is genuinely ambiguous: list it in `docs/SERVER-GAPS.md` with a recommended resolution and continue with a clearly marked stub.

## 7. Auth

- Define `trait AuthProvider { async fn headers(&self, hub: &HubId) -> Result<HeaderMap>; async fn refresh(&self, hub: &HubId) -> Result<()>; }`.
- Implement a development provider first (whatever the repo supports today, for example session or token) so everything else can be built and tested.
- Design for OAuth2 (authorization code + PKCE with loopback redirect on `127.0.0.1:<random port>`, with device-code as a fallback for headless). Tokens stored via `keyring`. Auth is deliberately deferred: do not block other work on it, but do not hardcode credentials handling anywhere outside this trait.
- Multi-hub from day one: every table and API call is keyed by `hub` (base URL) and `channel`. The user supplies a hub address; gate features on the version from `Manifest.php`.

## 8. File sync over WebDAV (deliverable: `solidified-dav`)

Decision: **use WebDAV**. Hubzilla's cloud files are already exposed over DAV; do not use or add custom file endpoints.

### Auth for DAV
Verify what Hubzilla's DAV accepts (HTTP Basic with channel credentials / app password, or tokens). OAuth2 bearer on DAV may not work. Put DAV credentials behind the same `AuthProvider` abstraction but allow a distinct DAV credential in the keyring. Document findings in `API-ASSUMPTIONS.md`. Never log credentials.

### Protocol layer
Implement a minimal DAV client on `reqwest` + `quick-xml` (do not pull a heavy DAV crate unless it clearly beats this): `PROPFIND` (Depth 0/1, requesting `getetag`, `getlastmodified`, `getcontentlength`, `resourcetype`, `getcontenttype`), `GET` (with `Range` and `If-Range`), `PUT` (with `If-Match` / `If-None-Match` for safe overwrites), `MKCOL`, `DELETE`, `MOVE`. Handle Hubzilla quirks you discover (ETag format, missing `getetag` on collections, permission-filtered listings).

### Sync engine
- Local root folder configurable per hub/channel, selectable subfolders ("selective sync").
- State table `file_state(hub, channel, path, local_hash, local_mtime, local_size, remote_etag, remote_mtime, last_synced, state)`.
- Change detection: remote via PROPFIND ETag comparison (use `getctag`/collection ETag shortcuts only if the server actually provides them); local via `notify` events, debounced, plus a full rescan on daemon start and on a slow timer as a safety net.
- Decision matrix (three-way: base = last_synced state):
  - changed locally only -> upload; changed remotely only -> download;
  - changed both -> **conflict**: keep both. Remote version stays at the original path, local version is renamed `name (conflict <host> <YYYY-MM-DD>).ext` and uploaded; emit an event and a notification.
  - deleted on one side, unchanged on the other -> propagate the delete, but **move to a local trash folder** instead of unlinking, with a configurable retention period. Never silently destroy data.
  - deleted on one side, changed on the other -> keep the changed copy, restore it on the other side.
- Safeguards: refuse to propagate a delete of more than N files (default 50 or 20%) in one pass without explicit confirmation; atomic downloads (write to a temp file in the same directory, fsync, rename); `.solidifiedignore` support plus built-in ignores (temp files, `.DS_Store`, `Thumbs.db`, partial-download suffix).
- Large files: ranged, resumable downloads; chunk-friendly uploads where the server allows, otherwise a single `PUT` with retry; bandwidth throttle option; configurable concurrency (default 2-3 transfers).
- Optional **on-demand mode**: list the remote tree and store metadata, but only download file contents when opened or pinned, to keep disk usage low. v1 may implement "selective folders" only, but design the state table so on-demand can be added.
- Handle: case-insensitive filesystems (macOS, Windows) vs case-sensitive remote, reserved Windows filenames, path length limits, Unicode normalization (NFC/NFD on macOS), symlinks (skip by default), clock skew (rely on ETags and hashes, not timestamps).
- Expose progress and state through IPC `status` and events.

## 9. Content sync

- **Reads**: the TUI reads only from SQLite. The daemon fills it.
- **Pull**: per-resource cursors (stream, notifications, chat, connections) stored per `(hub, channel)`. Use deltas if the API supports them; otherwise fall back to fetching recent pages and diffing by id and `edited` timestamp, and log this in `SERVER-GAPS.md`.
- **Outbox**: every user action (post, comment, like, mark-read, etc.) becomes an `outbox` row with `id`, `idempotency_key`, `kind`, `payload`, `created_at`, `attempts`, `next_attempt_at`, `state`. The daemon flushes it with exponential backoff and jitter. The UI shows pending / sent / failed. Permanent failures (4xx other than 408/429) are surfaced to the user with retry/discard, never silently dropped.
- **Optimistic UI**: show queued items locally immediately, reconcile with the server id after success.
- **Offline detection**: do not trust OS "online" flags alone; use request outcomes and a cheap health probe (Manifest endpoint) with backoff.
- **Search**: SQLite FTS5 over cached posts for offline search.
- **Retention**: configurable cache limits (max age, max items, max media cache size) with periodic pruning and `VACUUM` scheduling in the daemon.

## 10. Notifications

- Daemon owns notifications via `notify-rust`. Sources: new notification items, mentions, direct messages, chat, file-sync conflicts, outbox permanent failures.
- Dedupe by stable id so reconnects and restarts do not re-notify; keep a `notified` table.
- Respect user config: per-type enable, quiet hours, grouping/coalescing when many arrive at once.
- Platform notes to handle and document: D-Bus availability on Linux (degrade gracefully with a log line, no crash), macOS permission prompt behavior, Windows toast app-id registration.
- Transport: websocket push if available, otherwise adaptive polling (longer interval when idle or on battery, shorter when the TUI is open).
- Clicking a notification should ideally open/focus the TUI at the relevant item; if not feasible cross-platform, document the limitation.

## 11. TUI

- `ratatui` + `crossterm`, event-driven (redraw on input/event, not on a fixed tick). Idle must be near 0% CPU.
- Views for v1: Feed, Post detail with comments, Notifications, Chat, Connections, Files (sync status and conflict list), Compose, Settings.
- Keyboard-first (vim-style plus arrows), a help overlay, command palette. Mouse optional.
- Images: `ratatui-image` with protocol detection and a halfblocks fallback; downscale to cell size, cache thumbnails on disk with a size cap, decode lazily and drop off-screen images. Never hold full-resolution bitmaps in memory.
- Rendering: `solidified-render` converts the post body (BBCode or HTML per Section 6 findings) to styled `ratatui` text. Support the custom tags listed above; unknown tags degrade to plain text. Link handling: open in the system browser via the OS opener.
- Themes: TOML palette files. Port the web SPA's built-in themes (24, via CSS custom properties and the `data-theme` attribute; see `useTheme.ts` and the `THEMES` array) by writing a small script that generates TOML palettes from them, so palettes stay in sync. Support truecolor with a 256-color fallback. Ship the same names (Nord, Dracula, Catppuccin, Tokyo Night, and so on).
- Accessibility: no reliance on color alone, respect `NO_COLOR`, sensible behavior on narrow terminals and when the terminal is resized.
- Windows: verify behavior in Windows Terminal; document unsupported terminals.

## 12. Server gaps to document (do not implement server-side here)

Write `docs/SERVER-GAPS.md` with concrete proposals for anything missing, typically:
- Delta/`since` parameters and tombstones on stream, notifications, chat.
- Idempotency-key support on write endpoints.
- A version field in `Manifest.php` and a documented minimum client version.
- OAuth2 endpoints suitable for loopback/device-code and scopes.
- Notification endpoint with stable ids and an unseen count.
- Websocket handshake/auth, to align with the planned Go websocket service.
- Whether DAV accepts token auth.

## 13. Config and data locations

Use `directories`: config (TOML), data (SQLite, media cache, trash), cache, logs, per platform conventions. Document the schema and config keys. Provide `solidified-tui doctor` to print versions, paths, daemon status, DB integrity, DAV reachability, notification capability, and image protocol detection.

## 14. Testing and quality

- Unit tests for: renderer (BBCode edge cases), outbox state machine, sync decision matrix (table-driven, covering every cell in Section 8), DAV XML parsing (fixtures captured from a real Hubzilla instance).
- Integration tests: a mock HTTP server for API and DAV (for example `wiremock`) simulating offline, 5xx, 429, partial downloads, and ETag races.
- Property or fuzz test the path normalization and conflict-name generation.
- CI matrix: Linux, macOS, Windows; `cargo clippy -D warnings`, `cargo fmt --check`, `cargo deny` for licenses and advisories.
- Resource check: a script that runs the daemon idle and the TUI on a seeded DB and records RSS/CPU, failing CI if budgets in Section 2 are exceeded by a margin.

## 15. Packaging

`cargo-dist` for release binaries (Linux x86_64/aarch64 musl where feasible, macOS universal, Windows x86_64), plus Homebrew tap, AUR package, and winget manifest as follow-ups. Provide the systemd user unit, launchd plist, and Windows startup task as templates generated by `daemon install`.

## 16. Delivery order

1. **Discovery**: `API-ASSUMPTIONS.md`, `SERVER-GAPS.md`, `ARCHITECTURE.md` (stop and summarize before coding).
2. `solidified-api` + `solidified-store`; dev auth provider; read-only TUI Feed from SQLite populated by a manual `solidified-tui sync`.
3. Daemon, IPC, outbox; compose/like/comment working offline.
4. Notifications; websocket transport with polling fallback.
5. Renderer completeness, inline images, themes.
6. `solidified-dav`: protocol layer, then sync engine, then conflict handling and the Files view.
7. OAuth2 provider; `doctor`; packaging.

After each step: summarize what changed, what was verified, what is stubbed, and which assumptions turned out wrong.

## 17. Working rules

- Verify claims about the server in the repo; cite file paths.
- Keep dependencies minimal and justified; prefer small crates and avoid heavy frameworks.
- Never log tokens, passwords, or full post bodies at default log levels.
- Do not silently destroy user data (files, outbox items, drafts). Prefer trash, conflict copies, and explicit confirmation.
- Ask before making a decision that changes the architecture in Sections 3 and 8. Everything else, decide and document.
