# API assumptions (discovery, deliverable 0)

Read against:
- SPA/API: `/home/acad/Documents/Projects/Hubzilla/hubzilla-spa` at `649c94f`
- Hubzilla core: `/home/acad/Documents/Projects/Hubzilla/hz-ddev/core` at `e74a39894` (`STD_VERSION` 12.1, `boot.php:74`)

Paths below are relative to `hubzilla-spa/packages/spa-core/php/Api/` unless prefixed `core/` (Hubzilla core) or `spa/` (SPA repo root).

The prior prototype `~hz-tui/docs/api-gaps.md` captured live fixtures from the ddev hub; where it is cited, the claim was re-checked against the source here.

---

## 0. Corrections to the handoff

| Handoff says | Reality | Evidence |
|---|---|---|
| API in `src/Api/`, namespace `Theme\Solidified\Api` | `packages/spa-core/php/Api/`, namespace `Utsukta\SpaCore\Api`, shipped as a Composer package | `Router.php:2`, `spa/src/mod/spa.php:4-8` |
| `Manifest.php` may carry an API version | It is the **PWA web manifest** (`application/manifest+json`), no version of any kind | `Handlers/Manifest.php` |
| Auth will use Hubzilla OAuth2 | Core OAuth2 bearer tokens are only honored by core's `/api/*` module, **not** `/spa/*`. `/spa/*` is session-cookie + CSRF only | §3 below |
| Web SPA uses `@bbob/*` | Hand-written renderer `src/lib/bbcode.ts` (1442 lines); no `@bbob` dependency | `spa/packages/spa-core/src/lib/bbcode.ts`, `renderBody.ts` |
| Response envelope via `Response.php` | Holds for most handlers; `Item` and `Itemsrc` bypass it (73 `json_return_and_die` calls) | §2 below |
| Websocket may exist | Optional: the hub's live layer, where an admin runs it (2026-12-15). Otherwise none; unseen counts come from core's `/sse_bs` polled as JSON; browser push is Web Push | §8 below |

---

## 1. Endpoints relevant to the client

Dispatch: `spa/src/mod/spa.php` → `Router::dispatch()` (`Router.php:96`). `argv[1]` picks the handler from `Router::$map` (`Router.php:8-94`); method name = lowercased HTTP method. GET/DELETE/PUT/PATCH arrive via `Spa::get()` and are re-dispatched on `$_SERVER['REQUEST_METHOD']` (`spa.php:16-21`). Unknown resource → 404, missing method → 405. Path segments are `urldecode`d (`Router.php:101`), so item mids that are full URLs are passed percent-encoded and reassembled (`Handlers/Item.php:143-158`).

### Auth / session
| Method | Path | Notes | Source |
|---|---|---|---|
| GET | `/spa/login` | `{token}` — one-time form token, also set as cookie `spa_login_tok` (10 min) | `Handlers/Login.php:274`, `Auth.php:143` |
| POST | `/spa/login` | JSON `{username, password, token, remember}`; username = email or channel nick. Returns `{nick}` and a session cookie (1 year when `remember`). 10 fails / 15 min / IP → 429 | `Handlers/Login.php:279-352` |
| POST | `/spa/logout` | | `Handlers/Logout.php` |
| GET | `/spa/csrf` | `{token}` — session-scoped CSRF token, required as `X-CSRF-Token` on writes | `Handlers/Csrf.php` |
| GET | `/spa/nav` | Viewer identity (`viewer.uid` = 0 when anonymous; never absent), channels list, apps | `Handlers/Nav.php:37-131` |
| GET | `/spa/pconfig[?channel=nick]` | Per-user SPA prefs; Android client uses it to confirm login | `Handlers/Pconfig.php`; `hubzilla-android/.../AuthRepository.kt` |
| POST | `/spa/keymap` `{keymap}` | User's keyboard-shortcut overrides, JSON in pconfig `spa/keymap` (read back as `spa.keymap` from `/spa/pconfig`): `{version:1, enabled:bool, keys:{<action id>: <key>}}` — only differences from `keymap.json`; `""` = action unbound; keys in `keymap.json` v2 notation (`j`, `G` = shift+g, `g n` two-key sequence, `mod+k`; the server also accepts the terminal's named keys); `enabled:false` turns off the web's single-key bindings (chords and view/player keys stay). The TUI reads it from `/spa/pconfig` (`pull_nav` → hub doc `spa_prefs.keymap`) and applies `keys` under `keybinds.toml`; it ignores `enabled` | `Handlers/Keymap.php`; `lib/shortcuts.ts` `bindings()`; TUI `keymap.rs` `apply_synced` |
| GET | `/spa/settings/notifications` | flat `{vnotify1…15, always_show_in_notices, update_notices_per_parent, notify1…9, evdays, …}` as 0/1; `vnotify11` (admin) and `vnotify13` (no public stream) are left out when hidden | `Handlers/Settings.php` getNotificationSettings |
| POST | `/spa/settings/<section>` | partial JSON body: each section sets only the keys present (`isset`), so one key per request is safe to resend; features take `{feature, enabled}` (403 when locked), integrations `{action:"toggle-frontend", id, override}` | `Handlers/Settings.php` post, postDisplaySettings, postNotificationSettings, postFeaturesSettings, postIntegrationsSettings |
| GET | `/spa/admin/summary`, `/inspect-queue`, `/queueworker` | site admin only; summary `{accounts:{total,blocked,expired,expiring}, pending, channels, queue, plugins[], version}`; queue `{items:[outq rows], total}`; queueworker `{total, active_workers, by_command[{cmd,total}], jobs, settings{…}}` | `Handlers/Admin.php` getSummary, getQueue, getQueueworker |
| GET | `/spa/settings/features` | `{features:[{name, label, enabled, locked, …}]}`; the TUI keeps the enabled names (doc `features`) to show dislikes only with `dislike` on | `Handlers/Settings.php` getFeaturesSettings |
| GET | `/spa/webpages/:nick[?iid=N]` | List `{data:[{iid, mid, title, pagelink, mimetype, created, edited, is_private, view_url, edit_url}]}` (no body, no uuid); `?iid=` → one page with `uuid, body, summary, slug, …` (write_pages) | `Handlers/Webpages.php` get, formatDetail |
| POST | `/spa/webpages[/:nick]` | `{action:"create"\|"update"\|"delete", nick, …}`; create → `{iid, uuid, mid}`; `pagetitle` is the slug (empty → the uuid); update without `scope` keeps the ACL but rewrites `summary`/`mimetype` | `Handlers/Webpages.php` post |
| GET/POST | `/spa/manage` | Switch channel within the account | `Handlers/Manage.php` |

### Stream / feed
| Method | Path | Notes | Source |
|---|---|---|---|
| GET | `/spa/network` | Main ("grid") stream. Params: `start` (offset), `order` (`created`\|`commented`\|`unthreaded`\|ranked), filters `star, liked, conv, dm, unseen, gid, cid, xchan, net, search, tag, cat, lang, verb, file, has, dbegin, dend, cmin, cmax, pf` | `Handlers/Network.php`, `Concerns/StreamFilters.php:39-89`, `Concerns/StreamOrdering.php:66` |
| GET | `/spa/network/langs`, `/spa/folders`, `/spa/privacy-groups` | The filter widget's lists: `[{lang,total}]` (last 90 days, ≥3 posts); folder names (`string[]` without `counts=1`); groups `[{id,name,…}]` (needs the Privacy Groups app, else an error and an empty picker) | `Handlers/Network.php` langs, `Handlers/Folders.php`, `Handlers/PrivacyGroups.php` listGroups |
| GET | `/spa/hq-messages` | HQ/inbox, same filter params | `Handlers/HqMessages.php`, `StreamFilters.php:13-16` |
| GET | `/spa/channel/:nick` | Channel wall | `Handlers/Channel.php` |
| GET | `/spa/pubstream` | Public stream — **different pagination**: `data.posts`, `data.page`, `data.has_more` | `Handlers/Pubstream.php`; `~hz-tui/docs/api-gaps.md` §6 |
| GET | `/spa/display/:uuid` | Thread **root only** (`{post, blocked, imported}`), no comments | `Handlers/Display.php:176,219` |
| GET | `/spa/search` | | `Handlers/Search.php` |

### Item (post / comment / reactions)
Route table: `Handlers/Item.php:39-63`.

| Method | Path | Notes |
|---|---|---|
| GET | `/spa/item/:mid` | item + thread root |
| GET | `/spa/item/:mid/comments[/:count]` | **flat** list `{mid,total,comments}`; tree via `thr_parent → mid` (not `parent_mid`). Also `?offset ?order ?around ?flat ?branch`. Deleted parents appended as stubs (`Concerns/FormatsItems.php:159`) |
| POST | `/spa/item` | new top-level post. JSON `{body, mimetype, title, summary, category, location, profile_uid, nocomment, local_only, acl…}` → `{data:{post, comments:[]}}` (`Item.php:876-982`). Markdown is converted to BBCode before storage |
| POST | `/spa/item/:mid/comment` (alias `POST /spa/item/:mid`) | → bare `{success, iid, mid, uuid}` (`Item.php:1045-1050`) |
| POST | `/spa/item/:mid/{like,dislike,repeat}` | **toggle** → `{success, state:"added"\|"removed", counts}` (`Item.php:1053-1100`) |
| POST | `/spa/item/:mid/star` | toggle, or explicit `{starred: bool}` (idempotent form) (`Item.php:1205-1225`) |
| POST | `/spa/item/:mid/seen` | sets `item_unseen` on the item and its thread (`Item.php:~1840-1859`) |
| POST | `/spa/item/:mid/{edit,delete,pin,follow,unfollow,vote,reshare,accept,reject,tentativeaccept,addtocal,saveto,fetchreplies}` | |

### Notifications
| Method | Path | Notes | Source |
|---|---|---|---|
| GET | `/spa/notifications` | Up to 50 `notify` rows, unseen first; each `{notify_id, notify_link, name, url, photo, when, message, seen, b64mid}` | `Handlers/Notifications.php:24-81` |
| POST | `/spa/notifications/markread` | `{keys:[...]}` bucket names | `Handlers/Notifications.php:84-152` |
| GET | `/spa/notify/:id` | marks that notify row (and siblings with same parent/link) seen, returns `{link}` | `Handlers/Notify.php` |
| GET | `/sse_bs`, `/sse_bs/<bucket>[/<offset>]` | **core**, not `/spa`. Per-bucket unseen counts and rows (`network, dm, home, notify, intros, pubs, files, all_events, register, forum_<abook_id>`) | `spa/src/modules/notify/widgets/NotificationsAside.tsx:64-104` |
| POST | `/sse_bs` | form `sse_rmids=<b64mid,…>` marks items seen | `spa/src/modules/notify/rows.ts` (markSeenAndRefetch) |
| POST | `/spa/push-subscription` | Web Push subscription (browser endpoint + keys) | `Handlers/PushSubscription.php`, `spa/src/hooks/webpush.php` |

### Chat
Routes: `Handlers/Chat.php:5-15`. Key ones: `GET /spa/chat/:nick` (rooms), `GET /spa/chat/:nick/:room` (detail + presence), `POST …/messages` `{after_id?, before_id?, since?, limit≤100}` (`before_id` = the page just older than that id, oldest first, hubs since 2026-12-22; an older hub ignores it and answers with the latest page; `after_id` exact, hubs since 2026-12-15; it wins over `since`, which older hubs still need) (**POST, no CSRF**, `Chat.php:480`), `POST …/send`, `POST …/join|leave` (since 2026-12-19 `join` answers `{success, status}`, the viewer's saved status). Own presence status: `POST /spa/chat/:nick/status {status: online|away}` (local channels, CSRF) saves pconfig `spa/chat_status` and sets it on every room the viewer is in (`Chat.php` `setStatus()`/`ownStatus()`); presence rows carry it as `status`. Message body is BBCode (`Chat.php:623-634`). Federated rooms: `Handlers/ChatFed.php`. Since 2026-12-18 a room on another SPA hub can be used through your own hub: `POST /spa/chatfed/proxy {room_url, action: messages|send|join|leave|token, …the same params}` (session + CSRF) relays a signed call as your channel and answers in the room hub's shape; `token` is a grant for *that* hub's sidecar (`url` is its `wss://…/live`), or null; 502 = that hub has no SPA chat (`ChatFed.php` `proxy()`/`room()`, `chat-federation.md`). Web Push per room (rooms here too, since 2026-12-18): `POST /spa/chat/:nick/:room/push {push}`, the room list's `push` per room, and `push` on every chat bookmark (`ChatFed::setPush`/`pushOn`).
Verified on ddev (fixtures `chat-*.json`): the room list is 403 "Chatrooms app not installed" until the channel installs the app (`Chat.php:81`); a room has `{id, name, expire (min), in_room, is_owner}`; `messages` returns `{messages[{id, body, created (UTC), author_name, author_hash, …}], presence[], viewer_hash, room_name, …}`; `send` returns only `{success, created}` (no id), so a lost send is resolved by looking for our `viewer_hash` + same text after `lookup_since`. Since 2026-12-18 `send` also returns `message` (the stored row in the `messages` shape, with its `id`; additive, older hubs omit it), `messages` takes `presence: false` to omit the presence list, and a live client may send the signal `{here: true, away}` on `room:<id>`: the sidecar reports it in its heartbeat, which keeps the observer in `chatpresence` and removes them ≤30s after the socket closes (`Handlers/Live.php` `syncPresence`; `live-protocol.md`). `send` also re-enters presence (`Chat.php:652`); `messages` does not.

### Connections, profile, channels
- `GET /spa/connections` (filters `type`, `filter`, `limit`, `address`, `id`), `…/:id/perms|groups|profile`, `POST …/connect|:id/approve|:id`, `DELETE …/:id` — `Handlers/Connections.php:13-270`.
- `GET /spa/profile/:nick`, `/spa/profiles` — `Handlers/Profile.php`, `Profiles.php`.
- `GET /spa/siteinfo` — includes `version` (core project version, null when `hidden_version_siteinfo`), addons, themes, registration — `Handlers/Siteinfo.php:70-85`.

### Bookmarks
`packages/spa-core/php/Api/Handlers/Bookmarks.php` (verified live on ddev 2026-11-28). Bookmarks are core `menu` + `menu_item` rows; every route but `/chat` answers 403 unless the channel has the Bookmarks app (`Apps::system_app_installed`).
- `GET /spa/bookmarks` → `{menus:[{id, name, label, system, items:[{id, url, visit_url, title, order, is_chat, is_zid, private}]}]}`, folders by name, items by `order` then title. Show `label` (a post-derived folder's `name` is `"<hash16> Name"`). `url`/`title` come back HTML-decoded although core stores `&amp;`.
- `POST /spa/bookmarks {url, title, menu_id?, menu_name?, private?, ischat?}`: core `bookmark_add`, which does nothing for a link already in the target folder (resend-safe). Neither folder key = the default folder named after you (created on first use).
- `POST /spa/bookmarks/:id {title?, url?, menu_id?}` edits (keeps the ACL); `POST /spa/bookmarks/folder {menu_id?, name, desc?}` creates or renames, 409 when the channel already has a menu of that name.
- `DELETE /spa/bookmarks/:id`, `DELETE /spa/bookmarks/folder/:menu_id` (with its items); unknown ids → 404.

### Files (non-DAV, for reference only)
`/spa/files/:nick/{folder/:hash, meta/:hash, quota, download/:hash, search, …}` — `Handlers/Files.php:11-26`. File sync uses DAV (§9), but `quota` is a cheap way to show storage usage.

---

### Jellyfin now playing

`GET /spa/jellyfin-nowplaying` (no `channel`: own audience, `{data:{audience}}`),
`POST {audience}` and `POST {track:{title,artist,album,cover}|null, paused}`
(`Handlers/JellyfinNowPlaying.php`): the hub stores nothing while the audience
is `off` (answers `{stored:false}`), and drops a state older than 1200 s
(`STALE_SECONDS`), so pushes need a heartbeat. Jellyfin itself is never
reached through the hub (`src/modules/jellyfin/api.ts` header).

### Importing a post by URL

`GET /spa/search?url=<https URL>` (`packages/spa-core/php/Api/Handlers/Search.php` get): local
channel only (`Auth::requireLocalGet`), https only (400 otherwise). It fetches the post from its
hub (zot: the whole conversation; ActivityPub: needs the `pubcrawl` app, parents and up to
`spa/import_replies_limit` replies), stores it in our channel and answers `{data:{uuid}}`, read
back from `item` (lines 57, 126); 404 with a reason when nothing was stored. A repeat finds the
stored row and answers the same uuid. `Client::import_url`; the daemon then pulls the thread
(`pull_any_thread`, stream `opened`). The web's HQ Quick actions widget does the same.

### Drafts

`packages/spa-core/php/Api/Handlers/Drafts.php` (verified live on ddev 2026-11-28, fixture `drafts.json`):
drafts are unpublished `item` rows (`resource_type = 'draft'`, `item_unpublished = 1`).
- `GET /spa/drafts?type=post,article,…` lists the channel's drafts whose `route` JSON scope starts with one of the types (`[a-z]+` only), newest edit first, no paging: `{serverMid, scope, slug, category, extra, created, updated (ms), preview, body, title, summary, mimetype}` (formatDraft; markdown bodies come back decoded).
- `POST /spa/drafts {body, title, summary, mimetype, scope, slug, category, extra}` creates one and answers `{mid}`. Not idempotent.
- `POST /spa/drafts/update {mid, …}` sets only the keys sent (`array_key_exists`); missing ones, including `extra`, keep their stored values. Unknown mid → 404 `Draft not found`.
- `POST /spa/drafts/delete {mid}` hard-deletes it. Unknown mid → 404.
- The mid goes in the body, never the path (it is a full URL).
- Scopes the web writes (`src/shared/editor/composers/*`, `src/modules/hq/widgets/DraftsWidget.tsx`): `post:new`, `post:reply:<id>`, `article|card|webpage:new` / `:edit:<uuid>`, `note:new` / `note:edit:<mid>`, `wiki:<wiki>:<page>`, `dm:new` with recipients in `extra.to` (ACL entries with `xid`). Comments are never sent here (`CommentComposer` sets `autosave: false`).
- Core's "suppress duplicates" matches any item of the channel with the same body from the last 2 minutes, unpublished drafts included (comment in `createComposerStore.ts` submit). A draft must be deleted *before* the post made from it is sent, or the post is silently dropped.

## 2. Envelope, pagination, errors

Four shapes coexist; the client must parse all of them on every call.

| Shape | Emitted by |
|---|---|
| `{"data": X, "meta": {...}?}` | `Response::send` (`Response.php:6-18`) |
| `{"error": {"status": N, "message": "..."}}` with matching HTTP status | `Response::error` (`Response.php:40-46`) |
| bare object, no `data` | `Item.php`, `Itemsrc.php` via core `json_return_and_die` |
| `{"error": "<string>"}` with **HTTP 200** | same two handlers' failure paths, e.g. `Item.php:1065` |

So "HTTP 2xx" does not mean success for Item routes; check for an `error` key. There is no machine-readable error code; CSRF failure is identified by `message == "Invalid CSRF token"` (`Handlers/Csrf.php:163`; the SPA's `code === 'csrf_invalid'` branch in `src/lib/fetch.ts:9` is dead).

Pagination (`Response::paginate`, `Response.php:20-30`): `meta = {offset, limit, count, root_count, has_more, nouveau, …extra}`; request param is `start`. `has_more = root_count >= limit` (a full page ⇒ "maybe more"). Page size comes from the user's `itemspage` pconfig, clamped 1–30, default 10 (`Network.php:41`) — the client cannot request a size. Offset paging over a live, `created`-ordered list skips/duplicates items when new posts arrive. Ranked orders are cached 15 min server-side (`Concerns/CachesRanking.php`).

`pubstream` uses page numbers instead (see §1).

---

## 3. Auth

**What `/spa/*` accepts today: a Hubzilla PHP session cookie only.**
- Reads: `Auth::requireLocalGet()` → `local_channel()` (`Auth.php:10-22`).
- Writes: additionally `X-CSRF-Token` header equal to the `GET /spa/csrf` token. Since 2026-12-18 that is an HMAC of the session id (never stored; `Handlers/Csrf.php`), so it changes with the session cookie — after a re-login, drop the cached token (a 403 "Invalid CSRF token" says so too). A `$_SESSION['solidified_csrf']` value is still accepted. Some POSTs skip CSRF (chat `messages`, files `download`).
- Remote/OWA visitors can react and comment (`Auth::requireLoggedIn`, `Auth.php:43-50`).

**OAuth2 in core:**
- bshaffer `oauth2-server-php` with grant types `client_credentials` and OpenID `authorization_code` only (`core/Zotlabs/Identity/OAuth2Server.php:21-25`). **No `refresh_token` grant registered** (the class ships in vendor but is not added), no device-code grant, PKCE not enforced/configured.
- Bearer tokens are verified only in `api_login()` (`core/include/api_auth.php:14-60`), which is called only by core's `/api/*` router (`core/include/api.php:99-101`). Nothing in `/spa/*` or `Auth.php` reads `Authorization`. **An OAuth2 token does not authenticate `/spa/*`.**
- Clients are registered per channel through core's OAuth2 app UI (`core/Zotlabs/Module/Oauth2.php`), not dynamically.

**Dev provider (decision):** do what the SPA and Android client do — `GET /spa/login` → `POST /spa/login` with `remember: true` → keep the session cookie (in keyring) → fetch `/spa/csrf` and resend on 403 "Invalid CSRF token". Username + password also go in the keyring so the daemon can re-login when the session expires. This is the `AuthProvider` dev implementation; OAuth2 can't authenticate `/spa/*` directly, but a token can be exchanged for a session through a core `/api` call (verified; see SERVER-GAPS G1 for the plan, deferred).

Note: login stores one session per cookie; the TUI and daemon must share one cookie jar (or each log in), and CSRF token is per session.

---

## 4. Manifest / versioning

`/spa/manifest` is a PWA manifest: `name, short_name, icons, start_url, shortcuts…` — no API or schema version (`Handlers/Manifest.php`). Available signals:
- `/spa/siteinfo` → `version` (core version, may be null) (`Siteinfo.php:77`).
- `/spa/nodeinfo` → `software` (`Handlers/Nodeinfo.php`).
- spa-core package version `0.0.1` in `spa/packages/spa-core/package.json` — not exposed over HTTP.

**Assumption:** feature-gate by probing (404 = endpoint missing) until a version field exists. Health probe: `GET /spa/csrf` or `/spa/nav` (cheap, no DB-heavy work) rather than Manifest, which sends `Cache-Control: max-age=86400` and may be served from caches.

---

## 5. Post body format

**BBCode (raw), plus `mimetype`.** `body` is the stored source; `mimetype` `''` or `text/bbcode` means BBCode; other types (`text/markdown`, `text/html`, `text/plain`, `application/x-pdl`, `application/x-php`) are passed through decoded (`Concerns/FormatsItems.php:431-441`). Markdown input is converted to BBCode at write time (`Item.php:903`), so new posts are BBCode. No rendered-HTML field is returned.

The SPA renders client-side with its own `src/lib/bbcode.ts`, then `marked` for markdown and DOMPurify (`renderBody.ts:1-6,110-133`). Tags it handles include `zrl`, `zmg`, `nobb`, `summary`, `spoiler`, `share`, `attachment`, `crypt`, `embed`. `katex` is a dependency (`spa/package.json:44`) but is not referenced in `bbcode.ts`; how math is delimited still needs checking before writing the renderer.

**Decision:** `solidified-render` is a BBCode → ratatui renderer, with `bbcode.ts` and its tests (`bbcode-*.test.ts`) as the reference; markdown/plain as minor paths; HTML → strip to text.

---

## 6. Delta fetching and deletions

- **No delta parameters.** No `since`, `after_id`, `updated_since`, or cursor on `network`, `hq-messages`, `channel`, or `notifications`. `dbegin`/`dend` filter on `created` only (`StreamFilters.php:296-304`); in threaded mode the date applies to the thread root, so new comments on old threads are invisible to it.
- `order=commented` sorts threads by last activity (`StreamOrdering.php`); fetching the first N pages ordered by `commented` is the closest thing to "what changed".
- Edits: `edited` timestamp per item (`FormatsItems.php:428`).
- **No tombstones.** Deleted items vanish from results (`item_normal()` filters them); only deleted *parents* of surviving comments appear as stubs with `flags:["deleted"]` (`FormatsItems.php:159-216`).
- Chat: `messages` takes `since` (ISO datetime, strict `created >`), ≤100 rows (`Chat.php:484-497`). Second-precision timestamps mean messages sharing a second with the cursor can be missed; dedupe by `id` and re-request from `since - 1s`. Since 2026-12-15 it also takes `after_id` (`chat_id >`, exact); the client sends both (`pull_chat`), so an older hub falls back to `since`.
- Notifications: fixed 50-row window, no paging or cursor (`Notifications.php:34-56`).

**Assumption:** pull = re-fetch first K pages with `order=commented`, diff by `uuid` + `edited` + `comment_count`; treat an item missing from a window it should be in as "possibly deleted" and verify with `GET /spa/item/:mid` before removing locally.

---

## 7. Idempotency of writes

None. No endpoint reads an idempotency key or dedupes (grep for `idempot`/`dedupe` finds only unrelated code).

| Write | Retry-safe? |
|---|---|
| `POST /spa/item` (new post), `…/comment`, chat `send` | **No** — retry after a lost response duplicates the post |
| `like` / `dislike` / `repeat` | **No** — a toggle; a retry undoes the first request (`Item.php:1053-1090`) |
| `star` with `{starred: bool}` | Yes |
| `seen`, `notifications/markread`, `notify/:id` | Yes (set-to-value) |
| `delete` | Effectively yes (second call fails "not found") |

**Client mitigation until the server changes:** for likes, read `viewer_liked` before sending and only send if the state differs (and treat `state` in the reply as truth). For posts/comments, after a timeout, look for the post before retrying (search own recent wall items for the same body/title). Proposal for a real key goes in SERVER-GAPS.

---

## 8. Realtime

- No websocket in the SPA or core for this purpose (only the Jellyfin module uses one, against Jellyfin).
- The SPA **polls** core's `/sse_bs` (JSON) every few seconds while open (`NotificationsAside.tsx:64,1247-1271`). `/sse_bs/<bucket>/0` rebases `$_SESSION['sse_loadtime']`, so its paging is session-stateful.
- Browser push: Web Push via `/spa/push-subscription` + `spa/src/hooks/webpush.php`. Not usable by a native daemon without implementing a Web Push receiver.

- **`/sse_bs` is not side-effect free** (verified in step 4, `core/Zotlabs/Module/Sse_bs.php:26-126`): every plain GET rebases `$_SESSION['sse_loadtime']` and clears `XConfig(<channel xchan>, 'sse', 'notifications')`, the pending info/notice toasts. That XConfig is keyed by the **channel**, not the session, so any extra poller steals toasts from the user's browser tabs (core's `/sse` push reads the same list).

**Live layer (2026-12-15, optional per hub).** Spec: hubzilla-spa `src/docs/dev/en/3-data/live-protocol.md`; server: `packages/spa-core/php/Api/{Live.php,Handlers/Live.php}`, sidecar `packages/spa-live/server.ts`.
- `POST /spa/live/token {topics}` (CSRF; any logged-in observer) → `data: {url, v, token, topics, features}` or `data: null` when off (admin switch, or no sidecar heartbeat in 90 s; `Live::available()`). Hubs from before it answer 404 (no `live` route). The token lives 60 s; topics we may not join are dropped silently (`Handlers/Live.php` `allowed()`).
- Topics: `user:<channel_hash>` (own channel only; the hash is `GET /spa/pconfig` `data.hash`), `room:<cr_id>` (Chat's own permission and ACL checks).
- Connect `<url>?token=<token>`; frames `{v, type, id, topic?, from?, data?}`, at least once (dedupe by `id`). Control: `hello`, `subscribed`, `error`. Client → sidecar: `{type:"sub", token}` (a fresh token, same observer), `{type:"unsub", topic}`, `{type:"signal", topic, data}` (≤4 KB, ≤20/s, joined topics only; `from` is set by the sidecar).
- Events (ids only, fetch through `/spa/*`): `user:` `dm {mid, parent_mid}`, `notify {ntype}`, `chat {room}` (a room we own), `chat_remote {room}`; `room:` `chat {room}`, `presence`, and the client signal `{typing: bool}`.
- Bun pings an idle socket every 120 s; a dead one shows as a failed read.

**Decision (revised in step 4):** the client never calls `/sse_bs`. `Transport` trait with one implementation, `PollingTransport`, over `/spa/notifications` (a plain SELECT, no side effects), detecting changes itself by `(notify_id, seen)`. Feed-bucket unread counts (network/DM/home) are not shown; the feed refreshes through pulls. Where the hub runs the live layer, its frames only make those polls and pulls happen sooner (ARCHITECTURE §6).

---

## 9. Notification data

- Items: `/spa/notifications` rows carry a stable `notify_id` (DB id) → use as dedupe key for the `notified` table. `b64mid` links to the item for `otype == item`.
- Unseen total: computed inside `/spa/notifications` but **not returned** (`Notifications.php:34-38`); per-bucket unseen counts come from `/sse_bs`.
- `/sse_bs` rows have `notify_id` only for notify rows; others are keyed by `b64mid` (the SPA's `rowKey`, `spa/src/modules/notify/rows.ts`). Likes on the same post share a `b64mid`.
- `when` is converted to the **server's** default timezone, not UTC (`Notifications.php:74`) — store raw and treat as hub-local. Verified: a row created at 18:15 UTC came back as `23:45` on the ddev hub (UTC+5:30).
- The response has **no notification type** (`ntype` isn't returned), so per-type desktop switches can only distinguish "hub notifications" from client-side sources (outbox failures).
- `GET /spa/notify/:id` marks seen **every** unseen row with the same `parent`+`otype` or the same `link` (`Notify.php:40-47`): opening one "liked your post" also clears the comment on that post. Verified live; the client mirrors it optimistically.
- `POST /spa/notifications/markread {"keys":["notify"]}` marks all `notify` rows seen; other keys touch `item_unseen` buckets.
- Fixtures: `fixtures/api/notifications.json`, `notify-seen.json`, `notifications-markread.json`, `error-404-notify.json` (rows seeded for the `utsuktaspike` channel).

---

## 10. WebDAV

- Module `core/Zotlabs/Module/Dav.php` (SabreDAV), mounted at `/dav/`; files live under `/dav/<channel_nick>/`. (`/cloud/` is the HTML file browser over the same tree, `core/Zotlabs/Module/Cloud.php`.)
- Auth (`Dav.php:30-90`, `core/Zotlabs/Storage/BasicAuth.php`):
  - **HTTP Basic** with account email or channel nick + **account password** (`account_verify_password`, `core/include/auth.php:42`). There are no app passwords. Guest `atoken`s authenticate as an xchan, not a channel, so they get guest access only.
  - HTTP Signature (zot `hubloc` keys) — not practical for a client.
  - Existing session: `BasicAuth::check()` accepts `local_channel()` (`BasicAuth.php:185-187`), so the session cookie from §3 should also work. Needs a live test.
  - **No bearer/OAuth2.**
- Locks: SabreDAV file lock backend enabled (`Dav.php` lock plugin).

### 10a. Live spike results (ddev, 2026-11-22, SabreDAV 4.7.1)

Run: `scripts/dav-spike/spike.sh`, `spike2.sh` (need `HZ_USER`/`HZ_PASS`; write only under `/dav/<user>/utsukta-spike/` and delete it). Raw output and PROPFIND bodies: `fixtures/dav/`. Test channel `utsuktaspike` (account 41) was created in the ddev DB for this and left in place for future fixture captures.

**ETags are resource ids, not content versions.** `ETag = '"' . attach.hash . '"'` (`core/Zotlabs/Storage/File.php:323-329`), a UUID assigned at creation. It is **unchanged after the content is overwritten** and unchanged after MOVE (`run2.log`). Consequences:
- `If-Match` checks only "same file", not "same version": a PUT with an etag read *before* another change still succeeds (204, `run2.log` "lost-update check"). **No lost-update protection from the server.**
- `If-None-Match` → 304 and `If-Range` → 206 work mechanically, so a cached copy or a partial download would be accepted as current after a remote change. Do not use them for validation.
- `If-None-Match: *` on create works (201, then 412 when the file exists): safe create-only uploads.

**Change detection must use `getlastmodified` + `getcontentlength`**, both updated on PUT (`File.php:217-235`; seconds precision). Content hash only after download (BLAKE3, local).

**Collections:**
- No `getetag`, no `getctag` (404 in propstat), no `oc:checksums` (`fixtures/dav/propfind-root-depth0.xml`).
- A folder's `getlastmodified` = newest `edited` among its direct children (`core/Zotlabs/Storage/Directory.php:613-625`). A write deep in the tree also bumped the parent's value (observed one level up, `run2.log`). Deleting the newest child makes it go **backwards**; deleting an older child leaves it **unchanged**. So it cannot prove a subtree unchanged; it's only a hint.
- Channel root has no `getlastmodified` at all when empty.
- **Corrected in step 6:** `Depth: infinity` answers 207 but is **silently treated as `Depth: 1`** (the spike only checked the status). SabreDAV's `enablePropfindDepthInfinity` defaults to false (`core/vendor/sabre/dav/lib/DAV/Server.php:169,978`) and Hubzilla only enables it with the admin setting `system.propfind_depth_infinity` (`core/Zotlabs/Module/Dav.php:113`). A client can't tell which it got, so full listings walk the tree with one Depth-1 request per folder.
- **MOVE across folders ignores the new name** (found in step 6, verified live). `Directory::moveInto` (`core/Zotlabs/Storage/Directory.php:500-511`) calls `attach_move()` without the target name: the file keeps its old name in the new folder, and a clash becomes `name(1).ext` instead of 412, even with `Overwrite: F`. A rename **within** a folder goes through Sabre's `setName` and behaves (412 on an existing name). The client only renames within a folder (`Dav::rename` refuses the rest).
- `quota-used-bytes` / `quota-available-bytes` report the **host disk**, not the channel quota (728 GB used on a fresh channel). Use `/spa/files/:nick/quota` instead.

**Methods:** `OPTIONS` advertises `DAV: 1, 3, extended-mkcol, 2` and `GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, COPY, MOVE, LOCK, UNLOCK, REPORT`. Observed: MKCOL 201 / 405 if it exists / 409 if the parent is missing (no recursive MKCOL); PUT new 201, overwrite 204; chunked PUT without Content-Length OK; 3 MB round trip byte-identical; zero-byte PUT OK; `Range` GET → 206 with `Content-Range`; MOVE 201, `Overwrite: F` onto an existing target → 412; COPY 201; DELETE 204, again 404; DELETE on a folder removes it recursively.

**Names:**
- **Case-insensitive on the server.** PUT `case.txt` after `Case.txt` returned 204 and overwrote `Case.txt` (listing keeps `Case.txt`). The handoff assumed a case-sensitive remote; it is the other way round (MariaDB collation on `attach.filename`). Two local files differing only by case cannot both sync.
- NFC and NFD forms of the same name are stored as **two distinct files** (`propfind-spike-depth1.xml`). The client must normalize to NFC before upload and compare in NFC.
- `CON.txt` accepted (the server doesn't care about Windows reserved names; the client must when downloading to Windows).
- Dotfiles (`.hidden`) → 403 from **nginx** (`hz-ddev/.ddev/nginx_full/nginx-site.conf:78-79`, `location ~ /\. { deny all; }`), before PHP is reached. It depends on the deployment, but common: treat 403 on a dot-name as "unsyncable", report it, don't retry.
- **`.md`, `.tpl`, `.tgz`, `.log`, `.out` files → 403 from nginx too** (found in step 6): `location ~* \.(tpl|md|tgz|log|out)$ { deny all; }` (`hz-ddev/.ddev/nginx_full/nginx-site.conf:53-54`) matches `/dav/…` upload URLs as well. I believe Hubzilla's sample nginx config has the same rule, so many hubs will refuse these files over DAV; not verified against a production config. The client marks any 403 path `unsyncable` (retried after a day) and carries on; see SERVER-GAPS G12.
- hrefs come back percent-encoded in lowercase hex (`%c3%9c`); decode before comparing.

**Auth:** Basic with nick + account password works. **The `/spa/login` session cookie alone also works** for PROPFIND and GET (207/200), as `BasicAuth::check()` suggested. `/cloud/<nick>/` serves the same tree (207 when authenticated); anonymous `/cloud` PROPFIND on a private folder returned 200 (an HTML page, not a listing).

**Decision:** DAV reuses the session from §3 when present and falls back to Basic with the stored password; there is no separate DAV credential to manage unless SERVER-GAPS G9 introduces one. Sync state compares `(getlastmodified, getcontentlength)` per file; the ETag is stored only as the file's stable remote id, which also lets the client detect a server-side rename (same id, new path) on a full listing.

---

## Open items carried to SERVER-GAPS.md

1. Bearer/OAuth2 auth for `/spa/*` (plus refresh-token grant and PKCE) — blocks the target auth design.
2. Idempotency key on `POST /spa/item`, `…/comment`, chat `send`; explicit-state form for like/dislike/repeat.
3. Delta reads: `since`/`updated_since` cursor and tombstones on `network`, `hq-messages`, `notifications`; id-based cursor for chat.
4. API version field (in `/spa/siteinfo` or a new `/spa/version`) and a minimum-client-version.
5. Unseen notification count and paging on `/spa/notifications`; UTC timestamps.
6. Consistent error envelope in `Item`/`Itemsrc` (no HTTP-200 errors).
7. Client-settable page size on streams.
8. ~~Websocket handshake/auth for the planned Go service.~~ Done as the live layer (G8).
9. DAV: app-password or token auth.
10. DAV: ETags that change with content, collection ctag, NFC normalization (G10).

## New-post options and audience

- `POST /spa/item` (`Handlers/Item.php` createPost) takes `scope` = `public` | `contacts` (default; adds `public_policy: contacts` on the own wall) | `private` (allow = own hash) | `custom` (`contact_allow`/`group_allow`/`contact_deny`/`group_deny`; at least one allow, else 400), plus `summary`, `category` (comma list), `location`, `coord`, `expire`, `created` (a future one sets `delayed`), `nocomment`, `local_only` (honoured only with pconfig `spa.local_only_posts`), `poll_answers` (≥ 2 after trimming), `poll_expire_value`, `poll_expire_unit` (Minutes|Hours|Days|Weeks), `poll_multiple_answers`. `expire` and `created`: a bare `YYYY-MM-DDTHH:MM` is read in the *channel's* timezone, a value with an offset or `Z` as that instant. The web sends UTC with `Z` (`pickedToUtc` in `DateTimePicker.tsx`) and so does the TUI (`utc_time` in `tui/postopts.rs`; drafts keep local time), since the client's timezone may differ from the channel's.
- Audience entries come from core's `GET /acl?type=&count=…` (`Zotlabs/Module/Acl.php`, not `/spa`): type "" lists profile groups (`xid` `vp.<guid>`), privacy groups (`xid` = group hash) and connections; `xid` is urlencoded and decoded by the client (as `fetchConnections` in the SPA's `modules/network/api.ts`).
- Attachments go through core's `POST /wall_attach/<nick>` (`Zotlabs/Module/Wall_attach.php`, not `/spa`; the SPA's `wallAttach` in `modules/files/api.ts`): multipart field `userfile`, session cookie, no CSRF token. Answers `{"message": <BBCode>}`: a photo's `[zrl=…/photos/<nick>/image/<hash>][zmg=…]name[/zmg][/zrl]`, any other file `[attachment]<hash>,<rev>[/attachment]` (after `[zvideo]`/`[zaudio]` for media). A refusal (no channel, no storage permission, `attach_store` failure such as quota) is an empty 200 (`killme()`). The file starts visible to the channel only; `/spa/item` create runs `fix_attached_permissions`, which gives it the post's ACL.

## Section pages: settings, directory, admin, address book, help (2026-12-05)

Verified against `packages/spa-core/php/Api/Handlers/` and live on ddev.

- `POST /spa/settings/<section>` is **not** partial for every section. `profile` (postProfileSettings) and `channel` (postChannelSettings) write every field, defaulting missing ones to `''`/0 (`channel` also requires `permissions_role`); the terminal sends the whole form. `privacy`, `notifications`, `features` set only the keys sent. An unknown section answers the `display` data (`get()` defaults `$datatype`), not a 404.
- `POST /spa/profiles/:id` (updateProfile) keeps every field it isn't sent (`$data[k] ?? $p[k]`) and syncs `channel_name`/`xchan_name` for the default profile: the terminal sends only changed fields. `/spa/profiles/new` and `/:id/delete` need the `multi_profiles` feature (delete takes an empty `{}` body; before 2026-12-09 the server rejected that as "Invalid JSON body"). Delete moves the profile's connections back to the default; `GET /spa/profiles` puts `multi_profiles_enabled` in `meta`.
- `POST /spa/settings/locations {action: set_primary|drop|sync, id}`; the local location can't be dropped.
- Blocklist (`Handlers/Blocklist.php`, Superblock app): `GET /spa/blocklist` → `[{hash,name,address,url,photo,until}]`; `POST {action: block|unblock, author}` (author = address or hash).
- Privacy groups (`Handlers/PrivacyGroups.php`, Privacy Groups app): `POST /spa/privacy-groups {name, visible}` creates; `POST /:id` updates `name`, `visible`, `set_default_group`, `set_default_acl` (each optional); `POST /:id/toggle {xchan_hash}` adds or removes a member; `DELETE /:id` (soft delete, `pgrp.deleted = 1`); `GET /:id` → `{group, members}`, `GET /:id/members` → connections not in it.
- Guest tokens (`Handlers/Tokens.php`, Guest Access app): `GET /spa/tokens` → list + `meta {roles, quota}`; `POST /spa/tokens[/:id] {name, token, expires, role}` (name and token required, name without `@`, expiry any `strtotime` text); `POST /:id/delete`.
- Sources (`Handlers/Sources.php`, Channel Sources app): `POST /spa/sources {id?, xchan, words, tags, resend}` writes every field (missing = empty); `DELETE /spa/sources/:id`.
- Contact roles: `GET /spa/connections/permcats` (list + `meta.unassigned`), `DELETE /spa/connections/permcats?name=` (`Handlers/Connections.php`).
- Invite (`Handlers/Invite.php`): `GET` gives quota, `expire.due`, `default_lang`, `default_style`; `POST {recipients, subject, message, lang, style, expire?}` sends mail (not resent on a lost answer: outbox kind `hub_create`).
- Admin (`Handlers/Admin.php`, site admins): `GET /spa/admin/<section>`; `site` and `security` posts set only keys sent (security lists as newline text, read back as arrays); `accounts {action: approve|deny (reg_id) | block|unblock|delete (account_id)}`; `channels {action: block|unblock|allowcode|disallowcode|delete, channel_id}`; `features {<feature>: bool}`; `addons {action: toggle, name}`; `themes {action: toggle, theme}`; `service-classes {action: set_default, name}`. `GET /spa/admin/channels` is paginated (`data` = list); `accounts` nests `{data, meta, pending}` inside `data`.
- Address book (`Handlers/Addressbook.php`, CardDAV app): `GET /spa/addressbook` (books), `GET /:id` → `{addressbook, cards}`; card writes `POST /:id/card/(create|update|delete)` with `fn, org, title, note, tel[], tel_type[], email[]…, adr[][], adr_type[]`, `uri` in the body. Update **rebuilds TEL/EMAIL/IMPP/URL/ADR from the request** (core's `process_cdav_card`), so the terminal always sends the card's addresses back. The first `GET` activates the channel's CardDAV principal (core's `Cdav::activate`, also creating its default calendar).
- Help (`Handlers/Help.php`): `GET /spa/help/nav?section=user&lang=en` → `{tree: [{slug,label,path,hasContent,children}]}`; `GET /spa/help/topic?…&topic=<path>&format=raw` → `{content (Markdown), title}`. Topic paths keep only `[A-Za-z0-9_-/]`.
- `GET /spa/profile/:nick/connections` → `{connections: [{name,address,photo,url,…}], total, hidden}` (`Handlers/Profile.php` getConnections).
- `GET /spa/nav` `viewer.is_admin` decides the Admin entry (`Handlers/Nav.php`); `pull_nav` keeps `viewer` for it.
