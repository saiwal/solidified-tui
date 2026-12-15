# Server gaps

Proposals only — no server code is changed by this project (handoff §2.8). Each gap lists what the client does in the meantime, so none of them block client work.

Evidence for every "today" statement is in `API-ASSUMPTIONS.md`. Paths: plain = `hubzilla-spa/packages/spa-core/php/Api/`, `core/` = Hubzilla core.

Priority: **P1** blocks a target design goal; **P2** costs correctness or efficiency; **P3** is polish.

---

## G1. Token auth for `/spa/*` — P1

**Today:** `/spa/*` authenticates only by PHP session cookie (`Auth.php:10-30`). Core's OAuth2 bearer verification (`core/include/api_auth.php:14-60`) runs only for core's `/api/*`. Core registers `client_credentials` and `authorization_code` grants only (`core/Zotlabs/Identity/OAuth2Server.php:21-25`): no refresh tokens, no PKCE, no device code.

**Proposal:**
1. In `Auth::requireLocal()` / `requireLoggedIn()`: if `local_channel()` is empty and an `Authorization: Bearer` header is present, verify it with core's `OAuth2Server::verifyResourceRequest()` and set the channel for this request only (no session write, unlike `api_login()`, which calls `authenticate_success()` and creates a session).
2. Skip `Csrf::validate()` when the request was bearer-authenticated. CSRF protects ambient cookies; a bearer header is not ambient.
3. Core (`OAuth2Server.php`): add `OAuth2\GrantType\RefreshToken`; set `enforce_pkce` / accept `code_challenge` (supported by bshaffer ≥1.11) so a public client without a secret can use the loopback flow.
4. Scopes: at least `read`, `write`, `files`. Check them in the `Auth::require*` helpers.
5. Device code (RFC 8628): bshaffer has no grant for it. Lower priority — loopback + PKCE covers desktops; device code only matters on headless machines, which can also run `solidified-tui login` with password auth.

**Client meanwhile:** `SessionAuth` provider: `GET/POST /spa/login` with `remember: true`, session cookie + credentials stored in the keyring, re-login on 401, CSRF token re-fetched on 403 "Invalid CSRF token".

**Workaround found (verified on ddev, not built; deferred by the user):** an OAuth2 access token sent to any authenticated core `/api` endpoint (e.g. `GET /api/z/1.0/verify`) makes `api_login()` log the PHP session in and return a `PHPSESSID` (`core/include/api_auth.php:14-60`); that cookie works on `/spa/*` (uid set), the bearer alone doesn't. The session then lives 3 days past its last use, extended on every request (`core/Zotlabs/Web/SessionHandler.php:55-63`), so a running daemon keeps it alive. Costs: tokens last 3600 s with no refresh grant, so after >3 days offline the user approves again in the browser; no dynamic client registration (the user creates an app in the "OAuth2 Apps" app, `core/Zotlabs/Module/Oauth2.php`); the redirect URI must match exactly (bshaffer `require_exact_redirect_uri`), so the loopback port must be fixed. Plan when picked up: `solidified-tui login --oauth` (authorization code via browser + loopback), token → session once, store only the session cookie. A test client `utsukta-test` for the spike channel exists in the ddev DB.

---

## G2. Idempotency keys on writes — P1

**Today:** no write endpoint dedupes. `POST /spa/item`, `…/comment` and chat `send` duplicate on retry; `like`/`dislike`/`repeat` are toggles, so a retry reverses the first call (`Item.php:1053-1090`).

**Proposal:**
1. Accept an `Idempotency-Key` header (client UUIDv7) on every POST in `Item`, `Chat`, `Notifications`. Store `(uid, key) → response JSON` in core's `Cache` with a 24 h TTL; a repeat key returns the stored response without re-executing. One shared helper called from `Router::dispatch()` before `$handler->$method()` covers all handlers.
2. Reactions: accept an explicit target state, like `star` already does (`Item.php:1205-1225`): `POST /spa/item/:mid/like {"state": true|false}`. Toggle stays the default for the SPA.

**Client meanwhile:** reactions are sent only when the local `viewer_*` flag differs from the desired state, and the reply's `state` is authoritative. For posts and comments the outbox records "sent, response lost" separately and checks the user's recent wall for a matching body before retrying (SYNC-DESIGN).

---

## G3. Delta reads and tombstones — P2

**Today:** no `since`/cursor on `network`, `hq-messages`, `channel`, `notifications`. `dbegin`/`dend` filter `created` only and, when threaded, apply only to the thread root (`StreamFilters.php:296-304`). Deleted items disappear without a trace (`FormatsItems.php:159-216` keeps only stubs for deleted parents).

**Proposal:**
1. `?changed_since=<UTC ISO8601>` on stream endpoints: return threads where `item.changed > X` for any item in the thread (core already maintains `item.changed`), ordered by `changed ASC`, and return `meta.cursor` = max `changed` seen. An ascending order makes the cursor safe; the offset paging used today is not.
2. Tombstones: with `changed_since`, include items with `item_deleted = 1` as `{uuid, mid, flags:["deleted"]}` instead of filtering them out.
3. ~~Chat `messages`: accept `after_id` (`chat_id` is monotonic) in place of second-precision `since` (`Chat.php:484-497`).~~ **Done 2026-12-15**: `{after_id}` on `POST /spa/chat/:nick/:room/messages` (live-layer Phase 2); `since` still works.

**Client meanwhile:** re-fetch the first K pages with `order=commented`, diff by `uuid` + `edited` + `comment_count`; confirm suspected deletions with `GET /spa/item/:mid`. Chat: `since = last − 1 s`, dedupe on `id`. Log the cost in `doctor`.

---

## G4. API version — P2

**Today:** `/spa/manifest` is the PWA manifest, no version (`Handlers/Manifest.php`). `/spa/siteinfo` returns core's version, nullable by admin config (`Siteinfo.php:77`). spa-core's package version (`0.0.1`) is not exposed.

**Proposal:** `GET /spa/version` (no auth, no DB): `{"api": <int>, "spa_core": "<semver>", "features": ["changed_since", "idempotency", "bearer", …], "min_client": {"solidified-tui": "<semver>"}}`. Bump `api` on any breaking response change. The feature list lets clients gate on capability instead of version arithmetic.

**Client meanwhile:** detect features by probing (404/405 = missing) and cache the result per hub for a day.

---

## G5. Notifications endpoint — P2

**Today:** `/spa/notifications` returns a fixed 50-row window, unseen first, no paging, no count (it computes `unseenTotal` but doesn't return it, `Notifications.php:34-38`). `when` is converted to the server's timezone (`:74`). Per-bucket counts live in core's `/sse_bs`, whose paging is session-stateful.

Two more found in step 4: rows carry **no type** (`ntype` isn't returned), so a client can't offer per-type alert settings (comments vs likes vs mentions); and core's `/sse_bs`, the only source of bucket counts, **clears the channel's pending browser toasts on every GET** (API-ASSUMPTIONS §8), so it is unusable for a second client.

**Proposal:** add `meta.unseen` (the computed total), `?after_id=<notify_id>` for incremental fetch, `created` in UTC alongside `when`, and `ntype` (or a named `type`: comment, like, mention, dm, intro…) per row. Add `GET /spa/notifications/counts` returning the bucket counts with no session or XConfig side effects.

**Client meanwhile:** poll `/spa/notifications` (30 s with a TUI open, 2 min otherwise), dedupe on `notify_id`; no bucket counts; alert switches are only "hub" and "outbox failures"; timestamps stored as hub-local strings.

---

## G6. Consistent error envelope — P2

**Today:** `Item.php` (68 calls) and `Itemsrc.php` (5) use core's `json_return_and_die`, returning bare objects and `{"error":"<string>"}` with HTTP **200**.

**Proposal:** replace with `Response::send` / `Response::error` and real status codes, and add a stable `error.code` (`csrf_invalid`, `not_found`, `forbidden`, `rate_limited`, `validation`). The SPA's `fetch.ts:9` already checks `code === 'csrf_invalid'`, so this fixes a dead branch there too.

**Client meanwhile:** every response goes through one decoder that accepts all four shapes and treats a top-level `error` key as failure regardless of status.

---

## G7. Page size on streams — P3

**Today:** page size is the user's `itemspage` pconfig, clamped 1–30, default 10 (`Network.php:41`).

**Proposal:** honor `?limit=` (clamped to 1–50) when present.

**Client meanwhile:** more requests per sync; acceptable.

---

## G8. Realtime transport — P2 — **done 2026-12-15** (optional per hub)

**Today:** no websocket; the SPA polls `/sse_bs`; browser push uses Web Push (`spa/src/hooks/webpush.php`).

**Planned (2026-12-14):** a Bun sidecar instead of the Go service — `hubzilla-spa/src/docs/dev/en/6-roadmap/todo.md`, "Live layer". It keeps this proposal's frame shape and POST-minted token, at `POST /spa/live/token` and path `/live` (not `/realtime/ticket`, `/rt`); events carry ids only and the client fetches through `/spa/*`. Phase 3 there is the TUI's `WebsocketTransport`.

**Original proposal for the planned Go service (`saiwal/hubzilla-docker`):**
- Auth: the client gets a short-lived ticket from `POST /spa/realtime/ticket` (authenticated as in G1), then connects to `wss://<hub>/rt?ticket=…`. This avoids putting long-lived tokens in URLs or relying on cookies across services.
- Messages: `{"v":1,"type":"notify"|"item_changed"|"chat"|"counts","id":…,"data":{…}}`, at-least-once delivery, the client dedupes by `id`. On reconnect the client resyncs via G3 deltas rather than relying on replay.
- PHP side publishes events from the existing hooks (`spa/src/hooks/notifyrace.php`, `chatids.php`, the web push hook) to the Go service.

**Built (2026-12-15):** the live layer, hubzilla-spa `src/docs/dev/en/3-data/live-protocol.md`. Only where an admin runs the sidecar; the client uses it when `POST /spa/live/token` answers non-null, and polls as before otherwise (null, or 404 on an older hub). Client side: `solidified-sync/src/live.rs` (ARCHITECTURE §6). Not taken from the proposal: replay/resync on reconnect (the client re-polls instead) and `item_changed` (streams still come from pulls; `dm` is the only stream event).

**Client meanwhile:** polling transport behind the `Transport` trait.

---

## G12. Web server rules block files over DAV — P2 (deployment)

**Today:** ddev's nginx config denies `.md`, `.tpl`, `.tgz`, `.log`, `.out` and dotfiles by URL suffix (`hz-ddev/.ddev/nginx_full/nginx-site.conf:53-54,78-79`). The rules protect the web root, but they also match `/dav/<nick>/…`, so `README.md` or `server.log` can't be uploaded or downloaded (verified live in step 6).

**Proposal (deployment docs / hubzilla-docker):** exempt the DAV and cloud paths, e.g. add `location ^~ /dav/ { try_files $uri /index.php?q=$uri&$args; }` (and the same for `/cloud/`) before the deny rules, so those requests always go to PHP, where Hubzilla's own permission checks apply.

**Client meanwhile:** 403 → `unsyncable` with the server's reason, retried after a day, listed by `solidified-tui files` and the Files view; the rest of the pass continues.

---

## G9. DAV auth — P3

**Today:** DAV accepts HTTP Basic with the account password, HTTP Signatures, or an existing session (`core/Zotlabs/Module/Dav.php:30-90`, `core/Zotlabs/Storage/BasicAuth.php:99-127,185`). No app passwords; guest `atoken`s are xchan-scoped, not channel-scoped.

**Proposal:** per-channel app passwords (name, hash, scope `files`, revocable) checked in `BasicAuth::validateUserPass()` before `account_verify_password()`; or accept the G1 bearer token with `files` scope in `BasicAuth::check()`.

**Client meanwhile:** Basic auth with the account password from the keyring, stored separately from the session. Documented in `doctor` and in the login prompt as "this is your full account password".

---

## G10. DAV ETags don't change with content — P1 for file sync

**Today:** `File::getETag()` returns the attach UUID (`core/Zotlabs/Storage/File.php:323-329`). Overwriting a file keeps the same ETag, so `If-Match` gives no lost-update protection and `If-Range`/`If-None-Match` validate stale data (`fixtures/dav/run2.log`). Collections have no ETag/ctag; folder `getlastmodified` doesn't reflect deletes (`Directory.php:613-625`). Server is also case-insensitive on names and keeps NFC/NFD names as separate files.

**Proposal (core):**
1. `getETag()` = `'"' . hash . '-' . <revision> . '"'`, where revision is a counter or `edited` + `filesize`; any content write changes it. Changing the ETag format is backward compatible for well-behaved DAV clients.
2. Collection `getetag` / `getctag` that changes on any add, edit, rename or delete in the subtree (store a `rev` on the folder row and bump it up the ancestor chain on writes and deletes).
3. Normalize names to NFC on create.

**Client meanwhile:** detect remote changes by `(getlastmodified, getcontentlength)` from full listings (a Depth-1 walk: `infinity` is off by default, see API-ASSUMPTIONS §10a); before overwriting a remote file, PROPFIND it and compare those two values with the base state (a race window of one round trip remains, documented in SYNC-DESIGN); after a ranged resume, verify size and re-download if the metadata changed mid-transfer. Never use `If-Range` for resume validation.

---

## G11. DAV MOVE across folders — P3

**Today:** a cross-folder MOVE ignores the destination name and auto-renames clashes to `name(1).ext` instead of answering 412 (`core/Zotlabs/Storage/Directory.php:500-511` calls `attach_move()` without `$newname`, although `attach_move()` accepts one, `include/attach.php:2509`).

**Proposal (core):** pass `$targetName` through to `attach_move()`, and return 412 when the target exists and `Overwrite: F` was sent. Optionally enable `propfind_depth_infinity` by default, which would let clients list a tree in one request.

**Client meanwhile:** never moves files between folders over DAV; server-side moves are detected from listings and applied locally (SYNC-DESIGN B3), and local moves are synced as delete + upload.

---

## G13. The item routes refuse articles and cards, and hide their comments — P2

**Today:** `Handlers/Item.php` getItem resolves the item with `resolveItem()`, which deliberately accepts every item type ("Do NOT use item_normal() here", `Item.php:1944`), then re-reads it with `item_normal()` (`Item.php:277`, `:290`), which pins `item_type = 0` (`core/include/items.php:252`). An article (7), card (6) or webpage therefore answers `{"error": "Item not found"}` with HTTP 200. Its comments are stored with the parent's item type (verified on ddev: a reply to an article is `item_type = 7`), and getComments filters the children with the same `item_normal()` (`Item.php:355`), so `/spa/item/:uuid/comments` returns none of them. Replying (`createComment`, via `resolveItem`) and liking work.

**Proposal:** use `item_normal_search()` (types 0, 3, 6, 7), or the type-free clause `resolveItem()` uses, in getItem and for the children in getComments.

**Client meanwhile:** threads whose top is an article or card are read from `GET /spa/{articles|cards}/:nick?uuid=` (top and every comment; `solidified_sync::pull_any_thread`), and a like's read-before-toggle falls back to it too. Not covered: the lost-response check of a reply to an article (it looks in the comments route, so after a lost response the reply could be sent twice).

---

## G14. Duplicate suppression refuses Bcc copies of a DM, and forever when scheduled — P3

**Today:** with the channel feature "Suppress duplicates" on, core's `Module/Item.php` (`core/Zotlabs/Module/Item.php:999`) cancels any new item whose body equals one stored with `created > now - 2 minutes`; `Handlers/Item.php` reports it as a 400 "Post cancelled … (duplicate suppression)". The web's Bcc (`DMComposer.tsx`) and the terminal's both send one DM per Bcc recipient with the same text, so every Bcc copy is refused while the window lasts. A scheduled DM stores its future `created`, so the check matches until two minutes after the scheduled time: a scheduled Bcc copy can't be sent at all (verified on ddev 2026-12-05).

**Proposal:** in createPost, skip the duplicate check (or compare `received` instead of `created`) for DMs, whose recipients already tell copies apart; or take a Bcc list in one request and fan out server-side.

**Client meanwhile:** Bcc copies are queued after the visible DM and marked; an unscheduled copy refused as a duplicate waits 150 s and is retried (3 tries), a scheduled one fails at once with an explanation (`flush.rs`, `DUPLICATE_WINDOW`).

---

## Not gaps, but worth knowing

- `Login::post()` compares `account_flags !== 0` (`Login.php:336`); this works only if the DB driver returns ints. If logins fail with "Account is not active" on another DB setup, that comparison is the cause.
- `POST /spa/chat/…/messages` and `POST /spa/files/:nick/download` skip CSRF by design (read-only actions over POST).
