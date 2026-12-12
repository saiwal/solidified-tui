# Sync design

Covers content sync (pull + outbox) and file sync (WebDAV). Process model and tables: `ARCHITECTURE.md`. Server facts: `API-ASSUMPTIONS.md` (§ refs below). Workarounds exist because of `SERVER-GAPS.md` G2, G3, G10; each section says what changes when those land.

All sync code runs in the daemon (or in-process for `solidified-tui sync` / TUI "sync now" when the daemon is down). Only one sync engine runs per account at a time: the daemon lock (ARCHITECTURE §1) also serializes the in-process fallback.

---

# Part A — Content

## A1. Pull

No delta API exists (API-ASSUMPTIONS §6), so every resource uses a bounded re-fetch and a diff.

| Resource | Request | Stop / window | Diff key | Interval (TUI open / idle) |
|---|---|---|---|---|
| network | `GET /spa/network?order=commented&start=N` | stop at the first page where every thread is unchanged, max 3 pages | thread root `uuid`; changed if `edited`, `commented` or `comment_count` differs | 60 s / 10 min |
| hq | `GET /spa/hq-messages` same scheme | same | same | 60 s / 10 min |
| comments | `GET /spa/item/:uuid/comments` | threads changed in this pull (≤ 10 per pull, `THREADS_PER_PULL`), and the thread the user opens (IPC `fetch_thread`); a full fetch hides comments missing from it (deleted on the hub) | comment `uuid` + `edited` | on demand |
| notifications | `GET /spa/notifications` | the whole 50-row window | `notify_id` | from the transport (A4) |
| chat | `POST /spa/chat/:nick/:room/messages {since: cursor − 1 s}` | ≤100 rows, repeat while full | `id` | 10 s only for rooms the user has open or marked *watched*; others not polled |
| connections | `GET /spa/connections?limit=200`, paged | full | `abook_id` | 6 h, and after any connection write |

One pull = fetch → one write transaction (upsert rows, update `streams` order, update `cursors`) → emit `changed{resource}` over IPC if anything changed. Rows keep `raw_json`, so new server fields need no migration.

**Deletions.** A thread is *suspect* when it is in the local stream, its `commented` lies inside the time range covered by the pages just fetched, and it wasn't returned. Each suspect is checked with `GET /spa/item/:mid`: an error ("not found"/403) marks it `local_state = 'deleted'` (hidden, kept until retention prunes it); success means it simply moved (re-ranked). Comments: a comment present locally but missing from a full `/comments` fetch of its thread is marked deleted the same way. Cost is bounded by the window, so a deletion outside it is only noticed when the user opens that thread.

**When G3 lands** (`changed_since` + tombstones, detected via `Capabilities`): the strategy for network/hq switches to an ascending cursor and the suspect check is dropped. The table above stays as the fallback for hubs without it.

## A2. Outbox

Every user write becomes an `outbox` row first, in the same transaction as its optimistic local change. The daemon flushes it; the UI never sends directly.

Columns (as implemented, `solidified-store` migration 2): `id, idempotency_key, kind, target (item uuid), title, body, desired (for state-setting kinds), depends_on (outbox id), local_uuid (the optimistic row), created_at, attempts, next_attempt_at, state, last_error, server_ref`. Items are addressed by uuid, not mid: `resolveItem` accepts both and a uuid needs no URL escaping.

### Kinds

| Kind | Request | Retry-safe today? | How it's made safe |
|---|---|---|---|
| `post` | `POST /spa/item` | no | `unknown` state + lookup (A3) |
| `comment` | `POST /spa/item/:mid/comment` | no | `unknown` + lookup |
| `chat_send` | `POST …/send` | no | `unknown` + lookup by body in the next `messages` fetch |
| `react` (like), `dislike`, `repeat` | toggle endpoint | no (toggle) | store `desired` state, not "toggle"; send only if the server state differs (A3). Dislike/repeat state lives in the item's `raw_json` (`viewer_disliked`/`viewer_repeated`, `dislike_count`/`announce_count`), patched with `json_set`; no columns |
| `star` | `…/star {starred}` | yes | explicit state; the `starred` flag in `items.flags` and `raw_json.flags` (`set_starred`), re-applied over a pull while queued, undone on discard |
| `seen`, `mark_read`, `notify_seen` | set-to-value | yes | — |
| `delete`, `edit` | `…/delete`, `…/edit` | effectively yes | — |

`Idempotency-Key: <idempotency_key>` is sent on every request now; it is ignored today and becomes real protection when G2 lands, at which point the lookup in A3 is skipped for hubs that advertise it.

**Coalescing.** At enqueue time, a reaction for a target that already has an unsent (`pending`/`retry_wait`/`failed`) reaction row updates that row's `desired` instead of adding one (like → unlike → like = one "like"). A row already `sending` is not touched, so quick presses while the daemon is flushing can produce two requests; the final state is still right. `seen` rows for the same thread collapse. Posts and comments never coalesce.

**Ordering.** A comment on a post that is itself still in the outbox has `depends_on` = that post's row; it is not sent until the parent is `sent` and its `target` is rewritten to the server `mid`. Otherwise rows are independent and flushed oldest first, one at a time (fast enough so far; 2 in flight is allowed if it isn't).

### States

```
pending ──send──▶ sending ──2xx──────────────────────────▶ sent
                     │──connect error / 408 / 429 / 5xx──▶ retry_wait ──due──▶ sending
                     │──other 4xx, or {"error": …} body──▶ failed      (user: retry → pending | discard)
                     └──timeout / reset after the request
                        was written (non-idempotent kind)─▶ unknown ──lookup (A3)──▶ sent | pending
```

- "Connect error" = DNS, refused, TLS handshake, i.e. the request provably never reached PHP. Anything later on a non-idempotent kind is `unknown`, never a blind retry.
- As implemented, a **5xx or an unparsable 2xx on a post/comment is also `unknown`**, not `retry_wait` as the diagram suggests: a proxy 502/504 can arrive after PHP stored the post. Reactions still retry (they re-read state first).
- Backoff: full jitter, base 2 s, ×2, cap 15 min; `Retry-After` honored on 429. Attempts are unbounded for retryable errors (offline for a week is normal); the UI shows the age.
- 401 → `AuthProvider::refresh()` once, then retry immediately; repeated 401 pauses the whole outbox for that account and raises a "login required" event. 403 "Invalid CSRF token" → refetch token, retry once.
- A `{"error": "…"}` body with HTTP 200 (API-ASSUMPTIONS §2) is a 4xx-class failure.
- `failed` rows stay until the user acts. Discarding a `post` or `comment` copies its body into `drafts` first, so nothing typed is lost.
- `sent` rows are pruned after 7 days.

**Optimistic UI.** A queued post/comment is inserted into `items` with `uuid = "local:<idempotency_key>"` and `local_state = 'pending'`. On success the server's `uuid`/`mid` from the response (`post.uuid` for posts, `{uuid, mid}` for comments — API-ASSUMPTIONS §1) replace the local id in one transaction; on `failed` the row shows a failure badge with retry/discard. Reactions update `viewer_*` and counts locally and are reconciled by the next pull.

## A3. Resolving uncertainty without server idempotency

- **`unknown` post:** fetch the first page of `/spa/channel/<own nick>`; match an item authored by the account with `created ≥ outbox.created_at − 5 min` and identical `body` (after the server's markdown→bbcode conversion the body may differ, so match on the BLAKE3 of the whitespace-normalized *title + first 200 chars of plain text* as a fallback). Found → `sent` with `server_ref`. Not found → `pending` (retry). Remaining risk: the first request is still being processed when the lookup runs → a duplicate. The lookup waits at least 30 s after the failed attempt to shrink that window.
- **`unknown` comment:** same, over `GET /spa/item/:parent/comments`.
- **`unknown` chat message:** match `body` + own author in the next `messages` fetch.
- **Reactions:** before sending, `GET /spa/item/:mid`; send the toggle only if `viewer_liked` (etc.) ≠ `desired`. The reply's `state` (`added`/`removed`) is checked against `desired`; a mismatch (a concurrent change elsewhere) triggers one re-read and at most one corrective toggle. A reaction is never `unknown`: after a lost response, the next attempt re-reads state first, which makes it safe.

## A4. Notifications

Transport (ARCHITECTURE §6) decides *when*; this decides *what*.

1. Poll `/spa/notifications` (30 s while a TUI is subscribed, 2 min otherwise, backoff to 5 min on errors) and act only when the `(notify_id, seen)` list changed. Also fetched in every pull cycle, so `sync_now` refreshes it. **Not** `/sse_bs`: its GET clears the browser's pending toasts (API-ASSUMPTIONS §8).
2. Upsert rows by `notify_id`. For each unseen row whose key is not in `notified`, queue a desktop alert and insert into `notified` in the same transaction, so restarts never re-alert.
3. Coalesce: more than 3 new alerts in one pass → one summary alert ("7 new notifications").
4. Apply the switches (`hub`, `outbox_failures`; the hub sends no finer type, SERVER-GAPS G5), `desktop`, and quiet hours (local time, may wrap midnight) before showing; suppressed alerts still go into `notified`. Config: `config.toml` `[notifications]`, documented in `crates/solidified-tui/src/config.rs`.
5. Sources outside the hub feed the same path with synthetic keys: `conflict:<path>:<date>`, `outbox_failed:<id>`, `delete_guard:<pass id>`.
6. `when` is hub-local time (API-ASSUMPTIONS §9); stored as given and shown as relative time.

## A5. Online detection

Online = the last request outcome. After a connect error, the account goes offline: pulls and the outbox pause, and a probe (`GET /spa/csrf`) runs with backoff 5 s → 5 min. The first success resumes everything and triggers an immediate pull. OS network-change events only trigger an early probe.

---

# Part B — Files (WebDAV)

## B1. Model

A **root** maps a local folder to a remote folder: `(hub, channel, local_path, remote_path = /dav/<nick>/<subpath>, include: [top-level folders] | all)`. Several roots per account are allowed; they must not nest locally.

`file_state` (one row per path ever synced, per root):

| Column | Meaning |
|---|---|
| `key` | NFC, case-folded relative path — the identity used for matching (B5) |
| `path` | NFC relative path as last synced (display + local name) |
| `kind` | `file` \| `dir` |
| `remote_id` | the DAV ETag (stable attach id, *not* a version — API-ASSUMPTIONS §10a) |
| `remote_size`, `remote_mtime` | base remote version (`getcontentlength`, `getlastmodified`, seconds) |
| `local_size`, `local_mtime`, `local_hash` | base local version (`local_hash` = BLAKE3) |
| `last_synced` | time the base was written |
| `state` | `synced` \| `conflict` \| `error` \| `unsyncable` \| `placeholder` (reserved for on-demand) |
| `error`, `retry_at` | per-file failure info |
| `partial` | JSON `{tmp_path, remote_size, remote_mtime, remote_id}` for a resumable download |

The row is the **base** of the three-way comparison. It is written only after an action fully succeeds.

## B2. Scanning

**Remote.** A full listing per included top-level folder (or the root): a breadth-first walk of `PROPFIND Depth: 1` requests, one per folder, since Hubzilla silently downgrades `Depth: infinity` to 1 (API-ASSUMPTIONS §10a). Requesting `getetag, getlastmodified, getcontentlength, resourcetype, getcontenttype`. Folder `getlastmodified` is not trusted to skip subtrees (deletes don't bump it), so every scan is a full listing. Hrefs are percent-decoded, stripped of the root prefix and NFC-normalized.

Frequency: every 5 min idle, every 60 s while the TUI Files view is open, immediately after a local change has been uploaded (to catch server-side renames of what we wrote) and on `sync_now`.

**Local.** A full walk on daemon start and every hour; in between, `notify` events (debounced 2 s) mark paths dirty and only dirty paths are re-stat'ed. A file is *changed locally* iff it exists in the base and `(size, mtime)` differ **and** the BLAKE3 hash differs. An mtime-only change updates the base silently. Hashing runs on `spawn_blocking`; files over 64 MiB are hashed only when size/mtime changed.

**Root-unavailable guard.** If the local root folder is missing, unreadable, or empty while the base has more than 10 files, the pass aborts with an error event before planning anything. This catches unmounted drives and moved folders, which would otherwise look like "the user deleted everything".

## B3. Change predicates

For each `key` in base ∪ local ∪ remote:

- `L` ∈ { `same`, `changed`, `new`, `deleted`, `absent` } — `new` = no base, exists locally; `absent` = no base, not local.
- `R` ∈ { `same`, `changed`, `new`, `deleted`, `absent` } — `changed` = `(remote_size, remote_mtime)` differ from base.
- **Remote rename:** a `remote_id` that appears at a different key than in the base is a move. If the old key is `L = same`, apply it as a local rename (no transfer) and continue with the new key. Otherwise treat it as delete-at-old + new-at-new and let the matrix decide.
- **Local rename:** not detected in v1 (it becomes delete + new: one upload and one remote delete, which counts toward the delete guard). Matching local renames by `(size, hash)` is a later optimization.

## B4. Decision matrix

`decide(base, L, R) → Action` is a pure function, unit-tested with one test case per cell.

| # | Base | L | R | Action |
|---|---|---|---|---|
| 1 | yes | same | same | none |
| 2 | yes | changed | same | **upload** (B6 preflight) |
| 3 | yes | same | changed | **download** |
| 4 | yes | changed | changed | **download to temp, compare hash** — equal → update base; different → **conflict** (B7) |
| 5 | yes | deleted | same | **delete remote** (guarded, B8) |
| 6 | yes | deleted | changed | **download** (restore locally — keep the changed copy) |
| 7 | yes | same | deleted | **move local to trash** (guarded) |
| 8 | yes | changed | deleted | **upload** (restore remotely; `If-None-Match: *`) |
| 9 | yes | deleted | deleted | drop base row |
| 10 | no | new | absent | **upload** with `If-None-Match: *`; 412 → re-plan as #12 |
| 11 | no | absent | new | **download** |
| 12 | no | new | new | **download to temp, compare hash** — equal → write base; different → **conflict** |
| 13 | any | file | dir, or dir | file (type change) | **conflict**: the local entry is renamed (B7), the remote type wins at the path |

Directories: a dir in #10/#11 is created (MKCOL / `create_dir`) top-down before any file inside it. A dir in #5/#7 is deleted only if, after this pass's file actions, it holds nothing that isn't itself being deleted; a remote-deleted dir with locally new or changed files inside is re-created remotely instead (the files then follow #8/#10). Empty-dir deletes count toward the guard like files.

Rows in `conflict`, `error` (until `retry_at`) and `unsyncable` (until the local file changes) are skipped.

**Execution order** within a pass: local renames (B3) → MKCOL / local mkdir (top-down) → transfers (up to 2 concurrent, default) → deletes and trash moves (bottom-up), only after the guard check. Each finished action writes its base row immediately, so an interrupted pass resumes cleanly.

## B5. Names

- **Identity is NFC + case-folded.** The server matches names case-insensitively (`case.txt` overwrote `Case.txt`) and stores NFC and NFD names as different files (API-ASSUMPTIONS §10a). Every local and remote path is NFC-normalized before comparison; `key` = Unicode simple case fold of the NFC path. Uploads always use the NFC name.
- **Local case collision:** two local paths with the same `key` → the first (by byte order) syncs, the others are `unsyncable` ("differs only by case from …") and reported. Same for a remote listing that somehow returns two names with one key (pre-existing NFD/NFC duplicates): the one matching the base wins, the other is reported and left alone.
- **Downloading to Windows/macOS:** names that are invalid on the local OS (Windows reserved names like `CON.txt`, which the server accepts, characters `<>:"|?*`, trailing dot/space, components over 255 bytes, full paths over the platform limit) are `unsyncable` locally and reported. No silent renaming, because a renamed file would round-trip back as a new upload.
- **Dotfiles:** uploads may get a 403 from the web server (ddev's nginx denies `/\.`). A 403 on a dot-name → `unsyncable` until the local file changes, reported once.
- **Ignored, never synced:** `.solidified-part-*`, `.DS_Store`, `Thumbs.db`, `desktop.ini`, `~$*`, `*.tmp`, `*.swp`, `.solidifiedignore` patterns (gitignore syntax, read from the root and subfolders). Symlinks are skipped and reported once.

## B6. Transfers

**Download** (#3, #4, #6, #11, #12):
1. `GET` into `<dir>/.solidified-part-<remote_id>` in the destination directory; record `partial`.
2. Resume: if `partial` exists, PROPFIND Depth 0 first; same `(size, mtime, id)` as recorded → `Range: bytes=<part len>-`; otherwise delete the part file and restart. **Never `If-Range`** — the ETag doesn't change with content.
3. Check the received length equals `getcontentlength`; fsync; for #4/#12 hash and compare before deciding; then rename over the target (on Windows: `ReplaceFileW` semantics via `std::fs::rename`). If the target changed locally while downloading (stat differs from the plan), abort and re-plan that key.
4. Base = the new local stat + hash, and the remote values seen in step 2/the listing.

**Upload** (#2, #8, #10):
1. **Preflight:** `PROPFIND Depth 0` on the target. #2 requires `(size, mtime)` = base remote; #8/#10 require 404. A mismatch re-plans the key (usually becoming #4/#12). `If-Match` is not used — it only checks the file id (SERVER-GAPS G10).
2. `PUT` the whole file (`If-None-Match: *` for #8/#10). The server has no chunked-upload protocol; large files are a single streamed PUT, retried from the start on failure. 413 or a size-limit error → `error` with the message, no automatic retry.
3. `PROPFIND Depth 0` again for the new `remote_mtime`/`remote_size`/`remote_id`; base = those + the uploaded local stat/hash.

**Known race (accepted, documented to the user):** between the preflight in step 1 and the PUT, another client can write the same file and lose that write. The window is one round trip. Two more limits: the server's mtime has 1-second resolution, so another client's same-size edit within the same second as ours is invisible; and `LOCK` (DAV class 2 is advertised) is not used, because the web UI and other uploaders don't take locks, so it would protect nothing. All three go away with G10.

Bandwidth throttle: optional token bucket shared by all transfers of a root. Concurrency: 2 by default, configurable.

## B7. Conflicts

Remote keeps the original path. The local version is renamed to `name (conflict <host> <YYYY-MM-DD>).ext` (`<host>` = the local hostname, reduced to `[A-Za-z0-9-]`; a ` 2`, ` 3`, … suffix when the name exists; extension = after the last dot of the final component, none for dotless names), uploaded as a new file (#10), and the remote version downloaded to the original path. The base row for the original path is the remote version; the conflict copy gets its own row. Event + notification `conflict:<path>:<date>`. The Files view lists files whose name matches the conflict pattern; nothing is auto-resolved.

## B8. Deletes and the guard

- **Local deletes (#7)** move the file into `<data_dir>/trash/<hub>/<channel>/<YYYY-MM-DD>/<relative path>` (rename if same filesystem, else copy + fsync + remove). Kept for 30 days (config), then pruned by the daemon.
- **Remote deletes (#5)** use `DELETE`, which is permanent on Hubzilla. The data is already gone locally by the user's own action, so this matches intent; the guard covers accidents.
- **Guard:** after planning, count #5 + #7 actions (files and dirs). If `count > 50` or (`count > 20 %` of tracked rows and `count > 5`), the pass runs all other actions and **holds** the deletes: an event and notification `delete_guard:<pass>` with the count and a sample of paths. Held deletes run only after confirmation (`solidified-tui files confirm-deletes <root>` or the Files view), and are re-planned at that time, not replayed.
- Thresholds are per root and configurable.

## B9. Failures

- Per-file errors (5xx, timeouts, local I/O) → `error` with backoff (1 min → 6 h) and don't stop the pass.
- 401 → `AuthProvider::refresh()` once; if that fails, the pass stops and raises "login required". 507 / quota errors stop uploads for the root, downloads continue.
- A crash mid-pass is safe: base rows are only written after an action completes, part files are reused or discarded by step B6.2, and a rename into place is atomic.

## B10. Status and events (IPC)

`status.files[root] = {state: idle|scanning|syncing|blocked|error, last_scan, pending_up, pending_down, transferring: [{path, bytes, total}], conflicts, unsyncable, held_deletes}`. Events: `files_changed{root}`, `file_conflict{root, path}`, `delete_guard{root, count}`, `files_error{root, message}`.

## B11. Not in v1

- **On-demand mode:** `state = placeholder` rows hold remote metadata with no local file; opening/pinning hydrates via the normal download path. The schema allows it; no UI or OS placeholder integration yet.
- Local rename detection (B3). Also **remote** rename detection by `remote_id`: not built; a rename on the hub syncs as trash-old + download-new (no data lost, one extra transfer).
- Local file watcher (`notify`): passes run on the daemon's pull timer (60 s with a TUI open, 10 min idle) and on `s`/`solidified-tui files sync`; no hourly/fsevent split yet.
- Download resume across passes (B6 step 2): a failed download restarts next pass; `Dav::get_to` already supports ranges.
- `.solidifiedignore`: only the built-in ignores (B5) apply.
- Desktop alerts for conflicts and held deletes (A4.5): shown in `solidified-tui files` and the TUI Files view, not as notifications yet.
- Bandwidth throttle and parallel transfers (B6): transfers are sequential.
- Server-assisted change detection (G10): when a hub advertises content ETags and collection ctags, `R` switches to ETag comparison, the preflight becomes `If-Match`, and unchanged subtrees can be skipped by ctag.

---

# Part C — Tests these rules imply

- `decide()` table test: every row of B4 plus the guard, root-unavailable and type-change cases.
- Outbox transitions: one test per arrow in A2's diagram, including `unknown` → lookup found / not found, coalescing, and `depends_on`.
- Name mapping (property tests): NFC/NFD and case variants map to one key; conflict names never collide with existing names and keep the extension; Windows-invalid names are detected.
- DAV XML parsing on `fixtures/dav/*.xml` (percent-encoded lowercase hrefs, 404 propstats, missing collection etags).
- Integration (wiremock): ETag unchanged while content changes, a resume with changed metadata restarting the download, a 412 on `If-None-Match: *`, a 403 on a dotfile, a 5xx mid-transfer, and offline → online.
