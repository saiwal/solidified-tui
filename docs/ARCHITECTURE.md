# Architecture

Requirements: `../tui-client-handoff.md`. Server facts: `API-ASSUMPTIONS.md`. Server workarounds: `SERVER-GAPS.md`. Pull, outbox and file-sync rules: `SYNC-DESIGN.md`.

## 1. Processes

```
              ┌──────────────── one binary: solidified-tui ────────────────┐
              │                                                     │
   user ──▶ solidified-tui tui ──────── IPC (JSON lines) ────▶ solidified-tui daemon ──▶ hub: /spa/*, /sse_bs, /dav/
              │  reads                                   │ writes        │
              │  writes outbox                           │ reads outbox  │
              └────────────▶  SQLite (WAL)  ◀────────────┘               │
                                                                         ▼
   solidified-tui login|sync|post|doctor|daemon install  (one-shots; same libraries, no IPC needed)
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
  solidified-tui/            clap entry point; tui, daemon, cli modules; IPC; OS glue
```

Dependency direction (no cycles, no upward edges):

```
solidified-tui ─▶ solidified-sync ─▶ solidified-api, solidified-render (text fingerprints for A3 lookups)
   │            └──────────▶ solidified-store
   ├──────▶ solidified-dav ─▶ solidified-api (AuthProvider, HTTP client), solidified-store
   └──────▶ solidified-render
```

- `solidified-api` has no TUI, OS, keyring or SQLite deps. It takes an `AuthProvider` and a base URL; `solidified-tui` supplies the keyring-backed implementation.
- `solidified-render` depends only on `ratatui-core` (types), `unicode-width` and `serde`/`toml`. No I/O; the built-in palettes are embedded (`themes.toml`).
- OS integration (keyring, notifications, service install, file watching, IPC transport) lives only in `solidified-tui`, so the libraries stay reusable.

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

- Stream pruning: the first page of a stream pull (network, direct, channel; ordered by last activity) is complete for activity after its oldest entry, so synced items in that window it lacks have left the stream (deleted, or a thread no longer a DM) and are dropped from it (`Store::prune_stream`; items stay cached, queued ones are kept, ties with the boundary kept, pinned posts don't set the boundary; a page that is the whole stream prunes everything unlisted; an empty page prunes nothing).

## 7. Daemon

Current-thread tokio runtime. A single `select!` loop over:
- transport events / poll timer → pull engine
- outbox due timer → flusher
- file watcher (debounced) and DAV rescan timer → DAV engine
- IPC accept / client messages
- retention timer (prune caches, `PRAGMA optimize`, occasional `VACUUM` when the free-page ratio is high)
- shutdown signal

DAV transfers run as bounded concurrent tasks (default 2) inside the same runtime; hashing large files uses `spawn_blocking`.

Notifications: `solidified-tui/src/notify.rs`. `plan()` (pure) applies the switches, quiet hours and coalescing (more than `max_individual` → one summary); `show()` is one blocking call run via `spawn_blocking`. On Linux/BSD it's a direct `org.freedesktop.Notifications.Notify` call over the zbus 4 that keyring already brings in (notify-rust would add a second zbus major, verified with `cargo tree`); on macOS/Windows it's `notify-rust`. A failing call logs once and disables alerts until restart. Clicking an alert does not open the TUI (documented limitation).

Service install (`daemon install|uninstall`, **not built yet**: deferred to delivery step 7 with packaging; run `solidified-tui daemon` by hand until then) writes and enables: systemd user unit (Linux), launchd agent plist (macOS), a Task Scheduler logon task (Windows). Templates are embedded with `include_str!`.

## 8. IPC

Unix domain socket `$XDG_RUNTIME_DIR/solidified-tui-<hash of data dir>.sock` (or `<data dir>/daemon.sock` without a runtime dir), mode 0600 / named pipe `\\.\pipe\solidified-tui-<user>` (Windows, **not built yet**: the TUI there reports "daemon not running"). Ops implemented: `ping`, `status`, `sync_now`, `flush`, `subscribe_events`, `fetch_thread {uuid}`, `confirm_deletes`, `chat_watch {hub, channel, room?}` (the daemon polls that room every 5 s while a TUI is subscribed; `{}` stops and leaves the room); events `status` and `changed`. Line-delimited JSON, one object per line, every message carries `"v":1`.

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
- Themes: `scripts/gen-themes.py` generates `crates/solidified-render/themes.toml` from the SPA's `src/styles/theme.css` (25 schemes) and the Stardate theme's palette; `terminal` (default) uses no colours. User palettes: `<config dir>/themes/<name>.toml`. Colour mode: truecolor (`COLORTERM`), else nearest xterm-256, `NO_COLOR` → modifiers only. The LCARS frame was removed in favour of the web-style layout below (`[ui] frame` is still accepted and ignored).
- Layout (TUI-LAYOUT plan, mirrors the web's `Layout.tsx`): nav column | main column | widget column, status line and a key-hint bar for the focused panel at the bottom. Tab/Shift+Tab move focus between columns (lazygit-style highlighted border). Breakpoints follow the web's: nav from 110 cells (`lg`), widgets from 150 (`xl`); a hidden column opens as a drawer while focused (`tui/draw.rs` `columns`). The nav mirrors the hub's (`/spa/nav`, cached in `hub_docs` key `nav` by the sync every 6 h): pinned apps as Favorites, installed featured apps grouped as in `app-categories.ts`; entries without a terminal view open in the browser (`tui/nav.rs`). Widgets (`tui/widgets.rs`): the registry is generated by `scripts/gen-widgets.py` into `tui/widgets_gen.rs` (never hand-edit; re-run against `../hubzilla-spa`). Each page (TUI module → web module id, `Module::web_id`) shows the web slots: `header`/`contentTop` above the view, `footer` below, `right` in the widget column, `leftBottom` at the nav's foot; HQ has no view, only widgets. Slot contents follow `Slot.tsx`: globals, then the user's saved list (`hub_docs` `widget_layout`, from `GET /spa/pconfig` `data.spa.widget_layout`, refreshed every 30 min with the nav and saved searches) or the registry defaults; unknown, global or context-disallowed saved ids are dropped, except widgets the terminal draws, which show wherever they were put ("terminal only here"; the web hides them there); globals the terminal can't draw are left out (the web gates them by installed app). Widgets the terminal draws produce rows with an action (`widgets::rows`/`Act`); the rest are one-line "web only" stubs. Each drawable widget is a Tab stop. Widgets backed by other hub data (birthdays, scheduled posts, channel activity, delivery health, tasks, usage & quotas, activity heatmap, upcoming events) read a cached document `hub_docs` `w:<name>`: the TUI asks the daemon (IPC `fetch_docs {hub, channel, docs}`) for the ones the shown page needs when missing or older than 10 min, at most once a minute each; names map to paths only through the allowlist `solidified_sync::widget_doc_path`, so the IPC can't make the daemon fetch arbitrary URLs. Per-placement widgets (the web's multi-instance ones) keep their layout entry's `key` and `config` (`widgets::Placed`; focus and selection are keyed by widget id + placement number on the page): link list, HTML block (`solidified_render::html_to_text`), quote of the day (list generated from `QuoteWidget.tsx`), clock / countdown / world clock (named zones via `tzfile` from the system tz database), pomodoro (local state; the event loop then wakes every second, a clock every minute, otherwise never), embed (a link), chat room card, and hub-backed RSS, weather and stream cards (filtered / saved-search posts). Those ask for `i:<instance key>`; the daemon finds the entry in the cached layout and builds the request from its settings (`solidified_sync::instance_doc_path`, mirroring the web's). Settings form (`tui/settings.rs`, `e` on a widget or a layout-editor row; opens on its own when such a widget is added): typed fields per widget, saved as a layout edit (shared with the web); saving drops the widget's cached data so it's fetched again.
- Post layout (`tui/post.rs`, rules in `docs/TUI-DESIGN.md`): feed cards, list rows, the list preview and the thread window share one grid — selection gutter, 4×2 author avatar (picture from the media cache, else initials on a `theme.frame` colour picked by name), content column with body text at a 76-column measure. Threads: the top post as the hero, a `── n comments ──` rule, first-level replies at the post's column, deeper ones indented 3 cells per level (at most 4) with `│` guides in the `rule` tone; deeper replies say `↳ Name`. Selection is the `▌` gutter plus the theme's `raised` background (the web's `elevated`). Times are relative (`post::when`). Author picture URLs come from the item JSON (`author.photo.src`, `media::author_photo`); the daemon prefetches those of recent posts and their comments with the other images, and an opened thread's (`media::prefetch_thread`, after `fetch_thread`). Modal windows are at most 100 columns wide.
- Widget pictures: a widget row may carry a `Pic` (`tui/widgets.rs`): an avatar (4×2 cells beside the row's text; notifications, connections, birthdays, popular posts, the profile card's name row) or a banner (full width, 5 rows; the profile card's cover). The daemon downloads them with the post images (`media::prefetch`, widget pictures first: notification and connection photos plus the picture fields of the cached `w:profile`, `w:popular`, `w:birthdays` docs), and also right after a widget-doc fetch (event `changed` / `media`). The TUI keeps a picture only when images are on and the file is cached, so a widget never reserves space it can't fill; decoded thumbnails live in `App::thumbs` (by URL and cell size, at most 64, kept across feed selection changes). Only fully visible rows get their picture drawn.
- Channel page (nav `/channel`, web module `channel`): our own wall, stream `"channel"` pulled by `pull_channel` (`GET /spa/channel/:nick`, newest activity first like the other streams; the first page's `meta.pinned` posts are stored too and lead the feed, marked 📌). New posts are added to the wall stream as well as `network`. Widgets: `channel.details` (profile card, `/spa/profile/:nick`), `channel.tags` / `channel.categories` (Enter searches the cache for the term; the web filters the wall on the hub), `channel.archive` (counts per month, read-only), `channel.popular`; `channel.feed*` (every web wall layout) are the page's own feed. Not built: other channels' walls, hub-side tag/category/date filtering, pin/unpin from the terminal, places map, profile editing.
- Notepad page (`tui/notepad.rs`, web module `notepad`, always in the nav like the web's SPA-only modules): private notes from `GET /spa/notes?limit=50` (hub doc `notes`, fetched while the page shows) beside the selected note rendered. New and edited notes are written in the post composer under draft slot `note:` / `note:<uuid>` (so they autosave and show in the Drafts widget). Writes are outbox kinds `note_create` (`POST /spa/notes`; not idempotent, after a lost response it looks for a note with the same text), `note_edit` (`POST /spa/item/:uuid/edit` without `category`, so notebooks are kept; queued edits of one note coalesce) and `note_delete` (`POST /spa/item/:uuid/delete`; "Item not found" = done; drops queued edits). Queued ones show from the outbox; once sent, flush drops the `w:note*` docs. Widgets `notepad.tags` / `notepad.categories` (notebooks) / `notepad.archive` reuse the channel widgets' mappers with `?type=notes` (docs `note_tags`…); Enter on a tag or notebook narrows the notes (Esc shows all). `want_docs` forgets an ask once its doc arrives, so a doc dropped by a sent write is asked again at once (the 5 s limit only covers asks in flight). Not built: picking notebooks for a note, text search on the page (`/`), more than the newest 50 notes, attachments, quick-note and note-drafts widgets.
- Articles and cards pages (`tui/collection.rs`, web modules `articles` / `cards`, in the nav when the hub app is installed): the channel's own items from `GET /spa/{articles|cards}/:nick` (`Concerns/ItemCollection.php` getList; hub docs `articles` / `cards`, fetched while the page shows; the daemon walks the pages by `?start=`, up to 100 items, since the hub pages by the channel's `itemspage`), list beside the selected item (title, `when · 🔒 · series/deck #n · categories`, summary, body at the measure; J/K scroll it). New and edited ones are written in the post composer with its title row, draft slots `articles:` / `articles:<uuid>` (and `cards:`), title drafts under `<slot>#title`. Writes are outbox kinds `coll_create` (`POST /spa/{plural}/:nick` with the web composers' body: the audience the web preselects, i.e. `public_policy` "" when nav `viewer.default_scope` is "public" else "contacts", articles' `lang` from nav `language`, cards' template `freeform`; not idempotent, after a lost response it looks for one with the same title and text), `coll_edit` (`POST /spa/item/:uuid/edit` with title, body and the kept summary: that path leaves ACL, slug, series/deck, language and categories alone, where the collection POST would rewrite all of them from the body; like any item edit it linkifies hashtags; only BBCode items are edited here) and `coll_delete` (`POST /spa/item/:uuid/delete`, drops queued edits). Once sent, flush drops only that page's docs (`w:article*` or `w:card*`). Widgets `{articles,cards}.tags` / `.categories` and `articles.archive` reuse the channel widgets' mappers with `?type=articles|cards` (docs `article_tags`…); Enter on a tag or category narrows the list. `o` opens the selected one in the post window with its comments (reply and like there): the daemon's `fetch_thread` takes a top no account has cached from the hub into the internal stream `"opened"`, and for articles and cards reads top and comments from `?uuid=` on their own route (`solidified_sync::pull_any_thread`; the item routes refuse them, SERVER-GAPS G13). Not built: series/deck pages and reordering, slugs, summaries and categories in the composer, audience picker, translations, delayed publishing, the kanban board, popular/series/deck/drafts/showcase widgets, opening one on the web.
- Webpages page (`tui/collection.rs` as `Coll::Webpages`, web module `webpages`, in the nav when the hub app is installed): the channel's pages from `GET /spa/webpages/:nick` (`Handlers/Webpages.php` get; hub doc `webpages`: title, `pagelink`, `is_private`, `view_url`, no text; the uuid is the last part of `mid`), list rows `when (last edited) · 🔒 · /slug` beside the selected page, whose text and summary come from `?iid=` (doc `webpage:<iid>`, fetched while it is selected). It reuses the article/card outbox kinds with plural `webpages`: `coll_create` posts `{action:"create", nick, title, body, mimetype:"text/bbcode", pagetitle, scope}` to `/spa/webpages/:nick` (scope `public`/`connections` from nav `viewer.default_scope`, like `WebpageComposer.tsx`; the slug is made from the title, where the web leaves it to the uuid unless asked; after a lost response it looks for the same title and slug), `coll_edit` goes through `POST /spa/item/:uuid/edit` (keeps ACL and slug, `Item.php` editItem serves webpages) and `coll_delete` through `POST /spa/item/:uuid/delete`. Only BBCode pages are edited, and only once their text is here. `o`/`w` opens the page on the web (layouts and menus render there). Not built: blocks, menus and layout templates (web only), slug and audience pickers, layout template choice, summaries, the drafts widget. `scripts/gen-widgets.py` now also reads modules registered with a single-quoted id (webpages was missing).
- Wiki page (`tui/wiki.rs`, web module `wiki`, hub addon `wiki`; in the nav when the app is installed): the channel's wikis (`GET /spa/wiki/:nick`, doc `wikis`: name, format, 🔒), then one wiki's pages (doc `wiki:<wiki>`, Home first) beside the selected page (doc `wikipage:<wiki>/<page>`; the raw text, BBCode through the renderer, Markdown and plain text shown as typed). Names in paths and docs are the addon's url names (`solidified_api::wiki_name_encode`: anything but `A-Za-z0-9-_.~` becomes `(hex of its UTF-8)`); `widget_doc_path` and the client accept nothing else. The view asks for its docs after every key (like the calendar), so moving to a page fetches it. `n` takes a name in a line at the bottom: on the list a new wiki (outbox `wiki_create`, `POST /spa/wiki/:nick {name}`: BBCode, the channel's default audience, Home created by the hub; not idempotent, after a lost response it looks for the name), in a wiki a page name that opens the composer (an existing name edits that page). Pages are written in the post composer, draft slot `wiki:<wiki>/<page>`, and saved as `wiki_save` (`POST /spa/wiki/:nick/:wiki/:page {content}`, upsert in the wiki's format; queued saves of one page coalesce) or deleted as `wiki_delete` (`DELETE`, 404 = done; drops queued saves; Home can't be deleted). Queued saves show their text with `changing` (new pages `queued`); once sent, flush drops every `w:wiki*` doc. Not built: deleting or renaming wikis, renaming pages, history and revert, page format choice, wiki ACL, Markdown rendering, `[[links]]` between pages, the wiki-list widget.
- Public stream (web module `pubstream`, in the nav when the hub's Public Stream app is installed): the feed view on stream `"pubstream"`, pulled from `GET /spa/pubstream?page=N&limit=20` (`Handlers/Pubstream.php`; `{posts, page, has_more}` in `data`, so `Client::pubstream` builds the page meta). Not part of the regular sync: the TUI asks for hub doc `pubstream` while it shows the stream, and `pull_widget_doc` runs `pull_stream(…, "pubstream")` and stores an empty marker doc for the age (re-asked after `DOC_STALE`). `s` on any page also asks for that page's own docs at once (`App::view_docs`), whatever their age. Media prefetch includes the newest 20 public posts' authors once the stream has been shown. Not built: the hashtag and network filters (`tag`, `net`), the site firehose flag.
- Directory page (`tui/directory.rs`, web `/directory/people` and `/suggest`; web module `directory`, the same layout key as Connections): `GET /spa/directory` (`Handlers/Directory.php`, which asks the hub's directory server's `/dirsearch`) as hub docs `directory` (everyone, newest first), `dir_suggest` (`?suggest=1`) and `dir:<text>` (`?search=`, names and keywords). Rows are people on the grid: avatar (`photo`, prefetched for the first two docs), name with one state (connected or forum), address · location, description. `/` searches, `f` toggles suggestions, Enter on someone not connected asks, then queues outbox `connect`. Not built: paging past the first 30, sort orders, safe-search and local-only switches, the keyword cloud, ignoring a suggestion, profile view. Live-test note: ddev's `system.directory_server` is `https://zotsite.net`, a real directory, so this page was tested on a seeded doc only.
- Photos page (`tui/photos.rs`, web module `photos`): albums from `GET /spa/photos/:nick/albums` (`Handlers/Photos.php`; doc `photos`: name, count, newest, the cover as the row's avatar), then one album (`…/album/:hash`, doc `album:<hash>`; all its photos at `imgscale` 2, 640 px) as a list beside the selected photo, drawn by `draw::draw_thumb` from the media cache, with title, description, file name and NSFW below. After fetching photo docs the daemon downloads their covers and photos (`media::prefetch_photos`, at most 40 per fetch, private ones with the session cookie like every hub picture). `t` / `D` edit the title / description in a line at the bottom (outbox `photo_edit`, target `<id>/<field>`, `POST …/image/:id/{title|description}`; queued edits of one field coalesce), `d` deletes after asking (`photo_delete`, `DELETE …/image/:id`, 404 = done; drops queued edits). Once sent, flush drops `w:photos` and `w:album:*`. Not built: upload (multipart; adding images to a synced Files folder gives the same photos through DAV), albums create/delete/rename, moving photos, location, NSFW and ACL, likes and comments on photos, the map, photos outside albums, a full-size view.
- Saved searches (shared with the web, `Handlers/SavedSearches.php`): `+` in the feed while searching saves that search as `{label: text, params: {search: text}}` (outbox `saved_search_add`, target the label; a 409 "already exists" counts as done), `d` on a row of the Saved Searches widget asks, then queues `saved_search_delete` (target the hub id). Queued ones show in the widget at once (`App::reload` overlays the outbox); after sending, flush refetches `GET /spa/saved-searches` into the `saved_searches` doc instead of waiting for the 30-minute nav pull.
- New direct messages (`tui/recipients.rs`, the web's `NewDmPane` / `RecipientField`): `c` in the DM stream opens a "To:" picker over the connections that granted us `post_mail` (core's `GET /acl?type=m&count=500`, not `/spa`; hub doc `dm_recipients`, fetched while the DM stream shows; core urlencodes each `xid`, `Client::dm_recipients` decodes it). The recipient's hub silently drops a DM from anyone it hasn't granted, so nobody else is offered. Enter adds or removes the highlighted person; "Write the message →" opens a composer (subject + body) whose slot is `dm:<hashes as JSON>`, which is also its draft key. Sending queues outbox kind `post` with the hashes as target: `POST /spa/item` with `scope: "custom"` and only `contact_allow`, which core stores as `item_private = 2` (verified on ddev). The queued and sent copy show in stream `direct` only; the lost-response check looks there (`/spa/network?dm=1`). A discarded DM goes back to its `dm:` draft. Not built: Bcc (the web fans out one post per Bcc recipient), scheduled send, attachments, privacy groups (they'd stop it being a DM).
- Command palette (`tui/palette.rs`, Ctrl+K as on the web, `shared/views/search/CommandPalette.tsx`; not while typing a line, where Ctrl+K deletes to its end): a prompt over the page listing the nav's apps (the first 8 until something is typed, then every label that contains it) and, from two characters on, up to 8 cached posts and comments from the offline index (`Store::search`). Enter opens the app (web-only ones in the browser) or the post's window. The web also searches the hub's wiki, articles, cards, notes, files and bookmarks; not here.
- Calendar page (`tui/calendar.rs`, web module `cal`, nav path `/cdav/calendar`): month grid + that month's agenda from the channel calendar, fetched per month as hub doc `cal:YYYY-MM` (`/spa/cal/:nick?start=…&end=…`). Writes are outbox kinds `event_create` (not idempotent; after a lost response it looks for an event with that title on that day), `event_edit` / `task_done` (absolute; queued ones for the same target are replaced; `task_done` reads the task first because the endpoint toggles), `event_delete` (404 = done; drops queued edits of that event), `task_create` (not idempotent; looks for the summary). Queued writes show in the view from the outbox; once sent, flush drops the cached months, upcoming events and tasks so they're fetched again. Event forms reuse the settings form (`settings::Target::Event`): local `YYYY-MM-DD HH:MM` (or a bare date for all day) sent as RFC 3339 with the local offset, plus the local IANA zone as metadata. Not built: multi-day spans (an event shows on its start day), CalDAV calendars as targets, event audience (ACL; the hub defaults to public), categories filter, iCal import/export, recurring events, task edit/delete from the terminal. Stream filters are local (Starred, Unread, My posts via item flags/author; Direct messages switches stream) and combine with search. Windows (`tui/windows.rs`, the web's `ModalHost`): opened posts and composers are windows over the page, not page modes; each is a centred modal, a bottom-right dock (the page stays usable; Tab reaches it), a page takeover of the main column, or a minimised pill (`_`/Ctrl+↓, Ctrl+↑ restores). Defaults are the web's `spa.post_mode` / `spa.composer_mode` (cached as `hub_docs` `spa_prefs`), modal when unset; `m`/Ctrl+T cycles. Windows stack, so replying from an opened post returns to it. `.` opens a post's ⋯ action menu. The feed defaults to cards (the web's "feed" view; body cut to 8 lines, counts as an action-bar line), `V` or `[ui] view = "list"` for list + preview. Layout editor (`E`, the web's pencil; `windows.rs` `Popup::Layout`): the page's header/contentTop/right/footer slots with their entries; `a` add (what the web's picker offers minus multi-instance widgets, plus terminal-drawn widgets anywhere), `d` remove (not `locked` ones), `J`/`K` move, `r` reset a slot to defaults. Entries are edited as raw JSON, so web-only widgets and instance config survive. Each edit is outbox kind `widget_slot` (target `module/slot`, body = entries JSON or `null`), applied to `hub_docs` in the same transaction; same-slot edits coalesce. Flush re-reads `GET /spa/pconfig` and sets just that slot (`solidified_sync::set_slot`, like the web's `saveSlotLayout`), so web edits to other slots survive; `pull_nav` re-applies unsent edits over the hub's copy.
- Images: the **daemon** prefetches images of the 30 newest posts (≤10 per cycle, ≤5 MB each, 100 MB LRU cache in `<data>/media/`, atomic `.part`→rename, `.fail` markers retried after a day). Hub photos are fetched at Hubzilla's 640 px scale (`/photo/<id>-2`, `boot.php:287-290`); the session cookie is sent only to the hub's own origin. The **TUI** only reads the cache: `ratatui-image` (Kitty/Sixel/iTerm2, halfblocks fallback; no chafa, it's a C library) with the protocol queried before the input thread starts; only the shown post's images are decoded, bounded (≤4096 px a side, ≤32 MB allocation), resized to ≤14 rows at once and dropped on selection change. `[ui] images = false` disables both sides.
- Daemon down: the status line says "daemon not running"; writes still go to the outbox; `sync now` runs the engine in-process. While it is down the TUI looks for it every 10 s (`DAEMON_RETRY`, the only timer then) and on each key, and once connected reloads and asks for the page's docs, so a daemon started later is picked up by itself.

## 10. Secrets and config

- `SecretStore` in `solidified-tui` wraps `keyring`: entries `solidified-tui/<hub>/<channel>/{session,password}` (DAV uses the same two). Nothing secret in config, SQLite or logs; `tracing` fields carrying credentials or bodies are never recorded at `info` or above.
- Paths from `directories::ProjectDirs::from("", "", "solidified-tui")`: config `config.toml`, data `solidified-tui.db`, `media/`, `trash/`, logs under the data/state dir. Exact keys documented when the config struct exists.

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

## Jellyfin player

Mirrors the web module (`hubzilla-spa/src/modules/jellyfin/`): the client talks
to the user's Jellyfin server directly, never through the hub (`api.ts` header
explains why: a hub proxy would block home-LAN servers).

- API: `solidified_api::jellyfin` (sign-in, artists/albums/tracks, playlists,
  instant mix, search, favourites, movies/shows/episodes, lyrics, covers,
  stream URL, playback reporting, logout). Fixtures in `fixtures/jellyfin/`
  from `scripts/capture-jellyfin-fixtures.sh`; live test
  `crates/solidified-api/tests/live_jellyfin.rs` (verified against Jellyfin
  12.4.0 in a throwaway docker container, 2026-11-27).
- Sign-in: `solidified-tui jf login [server]` / `jf logout`, separate per
  device (user decision 2026-11-27), not the hub's encrypted vault. One server;
  the `JfSession` (holds the token) is keyring entry `jellyfin/session` (not
  per data dir: a test login replaces the real one). Login/logout tell a
  running daemon (`jf_reload`).
- Streams: `/Audio|Videos/{id}/stream?static=true&ApiKey=…`: mpv decodes
  everything, so no server transcoding. `ApiKey`, not `api_key` (12.x).
- Playback (`player.rs`): the **daemon** owns an `mpv --idle` child driven over
  its JSON IPC socket (`<daemon socket>.mpv`), so music outlives the TUI
  (process-model change approved by the user 2026-11-27). mpv runs only while
  something plays: started on play, quit on stop and at the end of the queue.
  Audio plays with `vid=no`; video opens mpv's own window. Position, duration
  and volume are polled once a second while playing (no `time-pos` observer:
  it fires per frame); pause is observed. Resume: `start=<PlaybackPositionTicks>`.
  Reports start / progress (10 s) / stopped to Jellyfin (play counts, resume
  points, dashboard). mpv is a runtime dependency, not linked.
- IPC: `jf_state`, `jf_fetch {doc}`, `jf_play {items, index}`, `jf_ctl {cmd}`
  (toggle next prev stop fwd back fav vol+ vol-), `jf_reload`; event `player`
  (the state, 1/s while playing and on every change) and `changed` resource
  `jellyfin` when a library doc arrived.
- Library docs: `hub_docs` under the pseudo account (`jellyfin`, `library`),
  keys `jf:<doc>` (`albums`, `artists`, `playlists`, `favorites`, `movies`,
  `shows`, `artist:<id>`, `album:<id>`, `playlist:<id>`, `series:<id>`,
  `mix:<id>`, `search:<q>`, `lyrics:<id>`); lists walk pages of 100, up to
  5000. Covers (`cover:<id>`) go to the media cache as
  `media::path_for(dir, "jellyfin:cover:<id>")`. Fetched on the TUI's ask,
  stale after 30 min.
- Hub side: "now playing" on the profile (`/spa/jellyfin-nowplaying`). The
  audience is hub doc `w:jf_np`, changed through outbox kind `np_audience`
  (`A` cycles off → self → connections → public). While it isn't off the
  daemon pushes `{track, paused}` (audio only) on track and pause changes plus
  a 5-minute heartbeat: ephemeral, sent directly like chat presence, not
  queued. No cover thumbnail yet (the web sends a 96 px data: URL).
- TUI page (`tui/jellyfin.rs`, in the nav under Entertainment when switched on in the web's Settings → Integrations, like the web: pconfig `spa/disabled_frontend_modules` lists it, kept in hub doc `spa_prefs` by `pull_nav`):
  tabs (←/→), drill-down with breadcrumb (Enter opens artists, albums,
  playlists, series; plays tracks, films, episodes with the rest of the list
  as the queue), `/` search, `i` instant mix, beside it the cover, progress,
  and the queue or synced lyrics (`l`). Player keys on the page: Space, `<`
  `>`, `[` `]` seek 10 s, `+` `-`, `x` stop, `*` favourite. `P` shares what
  plays (else the selection) as a new-post draft in the web's wording
  (`share.tsx`). Not built: SyncPlay, remote control of / by other Jellyfin
  sessions (both need Jellyfin's websocket), playlists editing, several
  servers, player keys on other pages.
- Media keys (Linux/BSD, `mpris.rs`): the daemon registers as an MPRIS player
  (`org.mpris.MediaPlayer2.solidified_tui.instance<pid>`) while the queue isn't
  empty, so laptop media keys, desktop player widgets and `playerctl` work.
  Properties are read from the player's state; controls go in as `PCmd::Ctl`
  (`seek <s>` / `seekto <s>` added for MPRIS). No `Seeked` signal, so a widget's
  progress bar may lag after a seek until it re-reads `Position`. macOS/Windows: none.
