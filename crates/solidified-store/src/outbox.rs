//! Queued writes (SYNC-DESIGN A2). Every user action is an outbox row written in
//! the same transaction as its optimistic local change; the daemon flushes it.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::items::{add_to_stream, upsert};
use crate::{Account, Error, ItemRow, Store};

/// A user action to queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `opts`: "" or a JSON object of more `POST /spa/item` fields
    /// (audience, poll, …; `Client::create_post`). Queued as the target.
    Post {
        title: String,
        body: String,
        opts: String,
    },
    /// A new direct message; `to` is the recipients' xchan hashes as a JSON
    /// array. Queued as a `post` with `to` as its target, shown in "direct".
    Dm {
        to: String,
        title: String,
        body: String,
    },
    /// `parent` is an item uuid, possibly the `local:` uuid of a queued post.
    Comment {
        parent: String,
        body: String,
    },
    /// Like (`true`) or unlike (`false`). Stored as the desired state, never as a toggle.
    React {
        target: String,
        like: bool,
    },
    /// Dislike or repeat (`on`) or take it back. Desired state, like `React`.
    Reaction {
        target: String,
        verb: Verb,
        on: bool,
    },
    /// Star (`true`) or unstar a post: local to this channel, never federated.
    Star {
        target: String,
        on: bool,
    },
    /// Mark one hub notification (and its siblings about the same post) seen.
    NotifySeen {
        notify_id: i64,
    },
    /// Mark every hub notification seen.
    NotifyAllSeen,
    /// Ask to connect (address or URL). The hub dedupes repeats.
    Connect {
        address: String,
    },
    /// Approve a pending connection request (`abook_id`).
    Approve {
        id: i64,
    },
    /// A chat message to one of our rooms.
    Chat {
        room: i64,
        body: String,
    },
    /// Set one slot of the shared widget layout: `target` is `module/slot`,
    /// `entries` the slot's JSON array, or `null` for the registry defaults.
    /// `layout` is the whole local layout with this applied ("" = none), kept
    /// as the optimistic copy in `hub_docs`.
    WidgetSlot {
        target: String,
        entries: String,
        layout: String,
    },
    /// Create (`id` None) or replace a channel-calendar event; `event` is the
    /// API body as JSON. Shown from the outbox until the next fetch.
    EventSave {
        id: Option<i64>,
        event: String,
    },
    EventDelete {
        id: i64,
    },
    /// A task done (or not); `task` is its ref as JSON (`{source, id}`…).
    TaskDone {
        task: String,
        done: bool,
    },
    /// A new task; `task` is the API body as JSON (`{summary, due?}`).
    TaskCreate {
        task: String,
    },
    /// A new notepad note (`uuid` None) or a note's new body. Shown from the
    /// outbox until the next fetch.
    /// `category`: the notebooks (comma list) to set, `None` to keep them
    /// (an edit) or set none (a new note). Queued in the title column as
    /// `#<categories>`.
    NoteSave {
        uuid: Option<String>,
        body: String,
        category: Option<String>,
    },
    NoteDelete {
        uuid: String,
    },
    /// A new article or card (`uuid` None; `page` is the create request body
    /// as JSON, `plural` "articles" | "cards"), or an edit of one (`page` is
    /// `{title, summary, body, plural}`). Queued with `target` = plural
    /// (create) or uuid (edit).
    CollSave {
        plural: String,
        uuid: Option<String>,
        page: String,
    },
    /// Queued with the plural as its body.
    CollDelete {
        plural: String,
        uuid: String,
    },
    /// A wiki page's new text (created if missing); `wiki` and `page` are url
    /// names. Queued with `target` = `wiki/page`.
    /// `commit`: the revision's message ("" = the hub's default), queued
    /// in the title column.
    WikiSave {
        wiki: String,
        page: String,
        content: String,
        commit: String,
    },
    WikiDelete {
        wiki: String,
        page: String,
    },
    /// A new wiki by name.
    WikiCreate {
        name: String,
    },
    /// A photo's title or description (`field`); queued with `target` =
    /// `<id>/<field>`, so the two coalesce separately.
    PhotoEdit {
        id: String,
        field: String,
        value: String,
    },
    PhotoDelete {
        id: String,
    },
    /// A new bookmark: the `POST /spa/bookmarks` body as JSON
    /// (`{url, title, menu_id?}`). The hub skips a link already in that folder.
    BookmarkAdd {
        bookmark: String,
    },
    /// A bookmark's `{title, url}` (`target` = its item id) or a folder's
    /// `{name}` (`target` = `folder/<menu id>`), as JSON. Queued edits of one
    /// target coalesce.
    BookmarkEdit {
        target: String,
        body: String,
    },
    /// A bookmark (item id) or a folder with its items (`folder/<menu id>`).
    BookmarkDelete {
        target: String,
    },
    /// Save a search under a label (`params` as JSON, the web's shape).
    SavedSearchAdd {
        label: String,
        params: String,
    },
    /// Remove a saved search by its hub id.
    SavedSearchDelete {
        id: i64,
    },
    /// Who sees the Jellyfin "now playing" on the profile (off|self|connections|public).
    /// A Matrix message (Messenger's Matrix tab), queued under the Matrix
    /// pseudo account; the idempotency key is its Matrix transaction id, so a
    /// resend after a lost response is deduplicated by the homeserver.
    MxSend {
        room: String,
        body: String,
        /// "" for a plain message, else the relation as JSON, kept in the row's
        /// `title`: `{"reply": id}`, `{"edit": id}`, `{"react": id}` (`body` is
        /// the key) or `{"redact": id}` (take back a reaction).
        rel: String,
    },
    NpAudience {
        audience: String,
    },
    /// One hub setting: `target` is `<section>/<key>` (a queued change of the
    /// same key is replaced), `body` the partial JSON body for
    /// `POST /spa/settings/<section>`.
    Setting {
        target: String,
        body: String,
    },
    /// Make one of the account's channels its default (`POST /spa/manage
    /// {set_default}`); a queued one is replaced.
    ManageDefault {
        channel_id: i64,
    },
    /// A plain write to an SPA route: `create` when resending it could make
    /// a second copy (a new group, guest, card…). `label` names it in the
    /// outbox view; `forget` lists the hub docs (without `w:`, as prefixes)
    /// it changes, dropped after it lands so they're fetched anew.
    Hub {
        create: bool,
        method: String,
        path: String,
        body: String,
        label: String,
        forget: String,
    },
    /// Approve or drop an item in the moderation queue (`iid`).
    Moderate {
        iid: i64,
        approve: bool,
    },
}

/// Reactions besides like. Their state lives in the item's JSON (no columns):
/// `Handlers/Item.php` toggleReaction, `FormatsItems.php` formatItem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Dislike,
    Repeat,
}

impl Verb {
    pub const ALL: [Verb; 2] = [Verb::Dislike, Verb::Repeat];

    /// The outbox kind, and the last segment of `POST /spa/item/:uuid/<verb>`.
    pub fn as_str(self) -> &'static str {
        match self {
            Verb::Dislike => "dislike",
            Verb::Repeat => "repeat",
        }
    }

    pub fn kind(self) -> OutboxKind {
        match self {
            Verb::Dislike => OutboxKind::Dislike,
            Verb::Repeat => OutboxKind::Repeat,
        }
    }

    /// The viewer's flag in the item JSON.
    pub fn flag(self) -> &'static str {
        match self {
            Verb::Dislike => "viewer_disliked",
            Verb::Repeat => "viewer_repeated",
        }
    }

    /// The count in the item JSON and in the toggle's response.
    pub fn count(self) -> &'static str {
        match self {
            Verb::Dislike => "dislike_count",
            Verb::Repeat => "announce_count",
        }
    }
}

/// Sets the viewer's `verb` flag on a cached item and moves its count with it;
/// nothing when the flag already says `on`.
pub(crate) fn set_reaction(
    tx: &Connection,
    acct: &Account,
    target: &str,
    verb: Verb,
    on: bool,
) -> Result<(), Error> {
    let (flag, count) = (format!("$.{}", verb.flag()), format!("$.{}", verb.count()));
    tx.execute(
        "UPDATE items SET raw_json = json_set(raw_json,
             ?4, json(CASE WHEN ?6 THEN 'true' ELSE 'false' END),
             ?5, MAX(0, COALESCE(json_extract(raw_json, ?5), 0) + CASE WHEN ?6 THEN 1 ELSE -1 END))
         WHERE hub = ?1 AND channel = ?2 AND uuid = ?3
           AND json_valid(raw_json)
           AND COALESCE(json_extract(raw_json, ?4), 0) != ?6",
        params![acct.hub, acct.channel, target, flag, count, on],
    )?;
    Ok(())
}

/// Adds or drops `starred` in a cached item's flags (the column and the JSON).
pub(crate) fn set_starred(
    tx: &Connection,
    acct: &Account,
    target: &str,
    on: bool,
) -> Result<(), Error> {
    // Drop "starred" from the array, then add it back when `on` (?4).
    tx.execute(
        "UPDATE items SET flags = (SELECT json_group_array(value) FROM (
             SELECT value FROM json_each(items.flags) WHERE value != 'starred'
             UNION ALL SELECT 'starred' WHERE ?4))
         WHERE hub = ?1 AND channel = ?2 AND uuid = ?3 AND json_valid(flags)",
        params![acct.hub, acct.channel, target, on],
    )?;
    tx.execute(
        "UPDATE items SET raw_json = json_set(raw_json, '$.flags', json((SELECT json_group_array(value) FROM (
             SELECT value FROM json_each(items.raw_json, '$.flags') WHERE value != 'starred'
             UNION ALL SELECT 'starred' WHERE ?4))))
         WHERE hub = ?1 AND channel = ?2 AND uuid = ?3
           AND json_valid(raw_json) AND json_type(raw_json, '$.flags') = 'array'",
        params![acct.hub, acct.channel, target, on],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxKind {
    Post,
    Comment,
    React,
    Dislike,
    Repeat,
    Star,
    NotifySeen,
    NotifyAllSeen,
    Connect,
    Approve,
    Chat,
    WidgetSlot,
    EventCreate,
    EventEdit,
    EventDelete,
    TaskDone,
    TaskCreate,
    NoteCreate,
    NoteEdit,
    NoteDelete,
    CollCreate,
    CollEdit,
    CollDelete,
    WikiSave,
    WikiDelete,
    WikiCreate,
    PhotoEdit,
    PhotoDelete,
    BookmarkAdd,
    BookmarkEdit,
    BookmarkDelete,
    SavedSearchAdd,
    SavedSearchDelete,
    NpAudience,
    Setting,
    ManageDefault,
    Moderate,
    /// `target` = `<METHOD> <path>`, `title` = `<label>\n<forget,…>`.
    HubWrite,
    HubCreate,
    MxSend,
    /// Push a draft to the hub (`target` = its draft row).
    DraftSave,
    /// Delete a hub draft (`target` = its mid).
    DraftDelete,
}

impl OutboxKind {
    fn as_str(self) -> &'static str {
        match self {
            OutboxKind::Post => "post",
            OutboxKind::Comment => "comment",
            OutboxKind::React => "react",
            OutboxKind::Dislike => "dislike",
            OutboxKind::Repeat => "repeat",
            OutboxKind::Star => "star",
            OutboxKind::NotifySeen => "notify_seen",
            OutboxKind::NotifyAllSeen => "notify_all_seen",
            OutboxKind::Connect => "connect",
            OutboxKind::Approve => "approve",
            OutboxKind::Chat => "chat",
            OutboxKind::WidgetSlot => "widget_slot",
            OutboxKind::EventCreate => "event_create",
            OutboxKind::EventEdit => "event_edit",
            OutboxKind::EventDelete => "event_delete",
            OutboxKind::TaskDone => "task_done",
            OutboxKind::TaskCreate => "task_create",
            OutboxKind::NoteCreate => "note_create",
            OutboxKind::NoteEdit => "note_edit",
            OutboxKind::NoteDelete => "note_delete",
            OutboxKind::CollCreate => "coll_create",
            OutboxKind::CollEdit => "coll_edit",
            OutboxKind::CollDelete => "coll_delete",
            OutboxKind::WikiSave => "wiki_save",
            OutboxKind::WikiDelete => "wiki_delete",
            OutboxKind::WikiCreate => "wiki_create",
            OutboxKind::PhotoEdit => "photo_edit",
            OutboxKind::PhotoDelete => "photo_delete",
            OutboxKind::BookmarkAdd => "bookmark_add",
            OutboxKind::BookmarkEdit => "bookmark_edit",
            OutboxKind::BookmarkDelete => "bookmark_delete",
            OutboxKind::SavedSearchAdd => "saved_search_add",
            OutboxKind::SavedSearchDelete => "saved_search_delete",
            OutboxKind::NpAudience => "np_audience",
            OutboxKind::Setting => "setting",
            OutboxKind::ManageDefault => "manage_default",
            OutboxKind::Moderate => "moderate",
            OutboxKind::HubWrite => "hub_write",
            OutboxKind::HubCreate => "hub_create",
            OutboxKind::MxSend => "mx_send",
            OutboxKind::DraftSave => "draft_save",
            OutboxKind::DraftDelete => "draft_delete",
        }
    }

    pub(crate) fn parse(s: &str) -> Self {
        match s {
            "post" => OutboxKind::Post,
            "comment" => OutboxKind::Comment,
            "dislike" => OutboxKind::Dislike,
            "repeat" => OutboxKind::Repeat,
            "star" => OutboxKind::Star,
            "notify_seen" => OutboxKind::NotifySeen,
            "notify_all_seen" => OutboxKind::NotifyAllSeen,
            "connect" => OutboxKind::Connect,
            "approve" => OutboxKind::Approve,
            "chat" => OutboxKind::Chat,
            "widget_slot" => OutboxKind::WidgetSlot,
            "event_create" => OutboxKind::EventCreate,
            "event_edit" => OutboxKind::EventEdit,
            "event_delete" => OutboxKind::EventDelete,
            "task_done" => OutboxKind::TaskDone,
            "task_create" => OutboxKind::TaskCreate,
            "note_create" => OutboxKind::NoteCreate,
            "note_edit" => OutboxKind::NoteEdit,
            "note_delete" => OutboxKind::NoteDelete,
            "coll_create" => OutboxKind::CollCreate,
            "coll_edit" => OutboxKind::CollEdit,
            "coll_delete" => OutboxKind::CollDelete,
            "wiki_save" => OutboxKind::WikiSave,
            "wiki_delete" => OutboxKind::WikiDelete,
            "wiki_create" => OutboxKind::WikiCreate,
            "photo_edit" => OutboxKind::PhotoEdit,
            "photo_delete" => OutboxKind::PhotoDelete,
            "bookmark_add" => OutboxKind::BookmarkAdd,
            "bookmark_edit" => OutboxKind::BookmarkEdit,
            "bookmark_delete" => OutboxKind::BookmarkDelete,
            "saved_search_add" => OutboxKind::SavedSearchAdd,
            "saved_search_delete" => OutboxKind::SavedSearchDelete,
            "np_audience" => OutboxKind::NpAudience,
            "setting" => OutboxKind::Setting,
            "manage_default" => OutboxKind::ManageDefault,
            "moderate" => OutboxKind::Moderate,
            "hub_write" => OutboxKind::HubWrite,
            "hub_create" => OutboxKind::HubCreate,
            "mx_send" => OutboxKind::MxSend,
            "draft_save" => OutboxKind::DraftSave,
            "draft_delete" => OutboxKind::DraftDelete,
            _ => OutboxKind::React,
        }
    }

    /// The reaction verb of a dislike/repeat row.
    pub fn verb(self) -> Option<Verb> {
        match self {
            OutboxKind::Dislike => Some(Verb::Dislike),
            OutboxKind::Repeat => Some(Verb::Repeat),
            _ => None,
        }
    }

    /// Can a retry after a lost response create a duplicate?
    pub fn is_idempotent(self) -> bool {
        !matches!(
            self,
            OutboxKind::Post
                | OutboxKind::Comment
                | OutboxKind::Chat
                | OutboxKind::EventCreate
                | OutboxKind::TaskCreate
                | OutboxKind::NoteCreate
                | OutboxKind::CollCreate
                | OutboxKind::WikiCreate
                | OutboxKind::DraftSave
                | OutboxKind::HubCreate
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxState {
    Pending,
    Sending,
    RetryWait,
    /// Response lost on a non-idempotent write; resolved by a lookup (SYNC-DESIGN A3).
    Unknown,
    Failed,
    Sent,
}

impl OutboxState {
    pub fn as_str(self) -> &'static str {
        match self {
            OutboxState::Pending => "pending",
            OutboxState::Sending => "sending",
            OutboxState::RetryWait => "retry_wait",
            OutboxState::Unknown => "unknown",
            OutboxState::Failed => "failed",
            OutboxState::Sent => "sent",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "sending" => OutboxState::Sending,
            "retry_wait" => OutboxState::RetryWait,
            "unknown" => OutboxState::Unknown,
            "failed" => OutboxState::Failed,
            "sent" => OutboxState::Sent,
            _ => OutboxState::Pending,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxRow {
    pub id: i64,
    pub idempotency_key: String,
    pub kind: OutboxKind,
    /// Item uuid the action applies to (comment parent, reaction target); empty for posts.
    pub target: String,
    pub title: String,
    pub body: String,
    pub desired: Option<bool>,
    /// The optimistic item row this action created (`local:<key>`), if any.
    pub local_uuid: String,
    /// UTC `YYYY-MM-DD HH:MM:SS`, comparable with hub timestamps.
    pub created_at: String,
    pub attempts: u32,
    pub state: OutboxState,
    pub last_error: String,
    /// `created_at` minus 10 minutes: lower bound when looking for this action on
    /// the server after a lost response, tolerant of clock skew (SYNC-DESIGN A3).
    pub lookup_since: String,
    /// Local files to upload and append to the body when sent: `[{path,
    /// bb?}]` JSON (`bb`: the hub's BBCode once uploaded), or empty.
    pub files: String,
}

const COLUMNS: &str =
    "id, idempotency_key, kind, target, title, body, desired, local_uuid, created_at,
    attempts, state, last_error, datetime(created_at, '-10 minutes'), files";

fn from_row(r: &Row) -> rusqlite::Result<OutboxRow> {
    Ok(OutboxRow {
        id: r.get(0)?,
        idempotency_key: r.get(1)?,
        kind: OutboxKind::parse(&r.get::<_, String>(2)?),
        target: r.get(3)?,
        title: r.get(4)?,
        body: r.get(5)?,
        desired: r.get(6)?,
        local_uuid: r.get(7)?,
        created_at: r.get(8)?,
        attempts: r.get(9)?,
        state: OutboxState::parse(&r.get::<_, String>(10)?),
        last_error: r.get(11)?,
        lookup_since: r.get(12)?,
        files: r.get(13)?,
    })
}

/// Sortable, unique enough for one user's actions: ms timestamp + per-process random bits.
/// ponytail: not a real UUIDv7; switch if the server ever validates the format (SERVER-GAPS G2).
pub(crate) fn new_key() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let rand = RandomState::new().hash_one(ms);
    format!("{ms:012x}-{rand:016x}")
}

/// A queued DM's recipients as their JSON array: its target minus the
/// options object that may end it (`["a","b",{"created":…}]`; recipients are
/// xchan hashes, never braces; parsed in `solidified-sync`'s `dm_target`).
pub fn dm_recipients(target: &str) -> String {
    match target.find(",{") {
        Some(i) => format!("{}]", &target[..i]),
        None => target.to_owned(),
    }
}

/// Where a queued post shows: a DM (recipients in `to`, a JSON array) only
/// among the DMs, as the hub fences them out of the other streams.
fn post_streams(to: &str) -> &'static [&'static str] {
    if !to.starts_with('[') {
        &["network", "channel"]
    } else {
        &["direct"]
    }
}

/// Current UTC time in the hub's timestamp format.
fn now_utc(tx: &Connection) -> Result<String, Error> {
    tx.query_row("SELECT datetime('now')", [], |r| r.get(0))
}

impl Store {
    /// Queues an action and applies its optimistic change, atomically. Returns the outbox id.
    pub fn enqueue(&mut self, acct: &Account, action: &Action) -> Result<i64, Error> {
        self.enqueue_files(acct, action, "")
    }

    /// [`Store::enqueue`] with files to upload when it's sent (`OutboxRow::files`),
    /// in the same transaction, so no flush sees the row without them.
    pub fn enqueue_files(
        &mut self,
        acct: &Account,
        action: &Action,
        files: &str,
    ) -> Result<i64, Error> {
        let tx = self.conn.transaction()?;
        let id = match action {
            Action::Post { .. } | Action::Dm { .. } => {
                let (to, title, body) = match action {
                    Action::Dm { to, title, body } => (to.as_str(), title, body),
                    Action::Post { title, body, opts } => (opts.as_str(), title, body),
                    _ => unreachable!(),
                };
                let key = new_key();
                let local = format!("local:{key}");
                let row = local_item(&tx, acct, &local, title, body, "", "[\"thread_parent\"]")?;
                upsert(&tx, acct, &row)?;
                mark_local(&tx, acct, &local, "pending")?;
                for stream in post_streams(to) {
                    add_to_stream(&tx, acct, stream, &local)?;
                }
                insert(
                    &tx,
                    acct,
                    &key,
                    OutboxKind::Post,
                    to,
                    title,
                    body,
                    None,
                    None,
                    &local,
                )?
            }
            Action::Comment { parent, body } => {
                let key = new_key();
                let local = format!("local:{key}");
                // Like the hub (`Handlers/Item.php` createComment): parent_mid is
                // the thread top, thr_parent the item replied to (post or comment).
                let (pmid, ppmid): (String, String) = tx
                    .query_row(
                        "SELECT mid, parent_mid FROM items WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
                        params![acct.hub, acct.channel, parent],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                    .unwrap_or_default();
                let root_mid = if ppmid.is_empty() || ppmid == pmid {
                    pmid.clone()
                } else {
                    ppmid
                };
                let mut row = local_item(&tx, acct, &local, "", body, &root_mid, "[]")?;
                row.thr_parent = pmid;
                upsert(&tx, acct, &row)?;
                mark_local(&tx, acct, &local, "pending")?;
                bump_thread(&tx, acct, &root_mid, parent, 1)?;
                // A reply to a queued post waits for that post (SYNC-DESIGN A2, ordering).
                let depends_on: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM outbox WHERE local_uuid = ?1 AND state != 'sent'",
                        params![parent],
                        |r| r.get(0),
                    )
                    .optional()?;
                insert(
                    &tx,
                    acct,
                    &key,
                    OutboxKind::Comment,
                    parent,
                    "",
                    body,
                    None,
                    depends_on,
                    &local,
                )?
            }
            Action::React { target, like } => {
                let current: Option<bool> = tx
                    .query_row(
                        "SELECT viewer_liked FROM items WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
                        params![acct.hub, acct.channel, target],
                        |r| r.get(0),
                    )
                    .optional()?;
                if current.is_some_and(|c| c != *like) {
                    tx.execute(
                        "UPDATE items SET viewer_liked = ?4,
                            like_count = MAX(0, like_count + CASE WHEN ?4 THEN 1 ELSE -1 END)
                         WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
                        params![acct.hub, acct.channel, target, like],
                    )?;
                }
                // Coalesce with a reaction that hasn't been sent yet (SYNC-DESIGN A2).
                let queued: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'react'
                           AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')
                         ORDER BY id DESC LIMIT 1",
                        params![acct.hub, acct.channel, target],
                        |r| r.get(0),
                    )
                    .optional()?;
                match queued {
                    Some(id) => {
                        tx.execute(
                            "UPDATE outbox SET desired = ?2, state = 'pending', attempts = 0,
                                next_attempt_at = 0, last_error = '' WHERE id = ?1",
                            params![id, like],
                        )?;
                        id
                    }
                    None => insert(
                        &tx,
                        acct,
                        &new_key(),
                        OutboxKind::React,
                        target,
                        "",
                        "",
                        Some(*like),
                        None,
                        "",
                    )?,
                }
            }
            Action::Reaction { target, verb, on } => {
                set_reaction(&tx, acct, target, *verb, *on)?;
                // Coalesce with one of the same verb that hasn't been sent yet.
                let queued: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = ?4
                           AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')
                         ORDER BY id DESC LIMIT 1",
                        params![acct.hub, acct.channel, target, verb.as_str()],
                        |r| r.get(0),
                    )
                    .optional()?;
                match queued {
                    Some(id) => {
                        tx.execute(
                            "UPDATE outbox SET desired = ?2, state = 'pending', attempts = 0,
                                next_attempt_at = 0, last_error = '' WHERE id = ?1",
                            params![id, on],
                        )?;
                        id
                    }
                    None => insert(
                        &tx,
                        acct,
                        &new_key(),
                        verb.kind(),
                        target,
                        "",
                        "",
                        Some(*on),
                        None,
                        "",
                    )?,
                }
            }
            Action::Star { target, on } => {
                set_starred(&tx, acct, target, *on)?;
                let queued: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'star'
                           AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')
                         ORDER BY id DESC LIMIT 1",
                        params![acct.hub, acct.channel, target],
                        |r| r.get(0),
                    )
                    .optional()?;
                match queued {
                    Some(id) => {
                        tx.execute(
                            "UPDATE outbox SET desired = ?2, state = 'pending', attempts = 0,
                                next_attempt_at = 0, last_error = '' WHERE id = ?1",
                            params![id, on],
                        )?;
                        id
                    }
                    None => insert(
                        &tx,
                        acct,
                        &new_key(),
                        OutboxKind::Star,
                        target,
                        "",
                        "",
                        Some(*on),
                        None,
                        "",
                    )?,
                }
            }
            Action::NotifySeen { notify_id } => {
                // Mirror the hub: siblings about the same post are marked too (`Notify.php:40-47`).
                tx.execute(
                    "UPDATE notifications SET seen = 1 WHERE hub = ?1 AND channel = ?2
                       AND (notify_id = ?3 OR (b64mid != '' AND b64mid =
                            (SELECT b64mid FROM notifications WHERE hub = ?1 AND channel = ?2
                               AND notify_id = ?3)))",
                    params![acct.hub, acct.channel, notify_id],
                )?;
                let target = notify_id.to_string();
                insert(
                    &tx,
                    acct,
                    &new_key(),
                    OutboxKind::NotifySeen,
                    &target,
                    "",
                    "",
                    None,
                    None,
                    "",
                )?
            }
            Action::NotifyAllSeen => {
                tx.execute(
                    "UPDATE notifications SET seen = 1 WHERE hub = ?1 AND channel = ?2",
                    params![acct.hub, acct.channel],
                )?;
                insert(
                    &tx,
                    acct,
                    &new_key(),
                    OutboxKind::NotifyAllSeen,
                    "",
                    "",
                    "",
                    None,
                    None,
                    "",
                )?
            }
            Action::Connect { address } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::Connect,
                address.trim(),
                "",
                "",
                None,
                None,
                "",
            )?,
            Action::Approve { id } => {
                tx.execute(
                    "UPDATE connections SET pending = 0 WHERE hub = ?1 AND channel = ?2 AND id = ?3",
                    params![acct.hub, acct.channel, id],
                )?;
                let target = id.to_string();
                insert(
                    &tx,
                    acct,
                    &new_key(),
                    OutboxKind::Approve,
                    &target,
                    "",
                    "",
                    None,
                    None,
                    "",
                )?
            }
            Action::MxSend { room, body, rel } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::MxSend,
                room,
                rel,
                body.trim(),
                None,
                None,
                "",
            )?,
            Action::Chat { room, body } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::Chat,
                &room.to_string(),
                "",
                body.trim(),
                None,
                None,
                "",
            )?,
            Action::WidgetSlot {
                target,
                entries,
                layout,
            } => {
                tx.execute(
                    "INSERT INTO hub_docs (hub, channel, key, value) VALUES (?1, ?2, 'widget_layout', ?3)
                     ON CONFLICT (hub, channel, key) DO UPDATE SET value = excluded.value",
                    params![acct.hub, acct.channel, layout],
                )?;
                // Each flush sets the slot absolutely, so a queued edit of the
                // same slot is simply replaced.
                let queued: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM outbox WHERE hub = ?1 AND channel = ?2
                           AND kind = 'widget_slot' AND target = ?3
                           AND state IN ('pending', 'retry_wait', 'failed')
                         ORDER BY id DESC LIMIT 1",
                        params![acct.hub, acct.channel, target],
                        |r| r.get(0),
                    )
                    .optional()?;
                match queued {
                    Some(id) => {
                        tx.execute(
                            "UPDATE outbox SET body = ?2, state = 'pending', attempts = 0,
                                next_attempt_at = 0, last_error = '' WHERE id = ?1",
                            params![id, entries],
                        )?;
                        id
                    }
                    None => insert(
                        &tx,
                        acct,
                        &new_key(),
                        OutboxKind::WidgetSlot,
                        target,
                        "",
                        entries,
                        None,
                        None,
                        "",
                    )?,
                }
            }
            Action::EventSave { id: None, event } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::EventCreate,
                "",
                "",
                event,
                None,
                None,
                "",
            )?,
            Action::EventSave {
                id: Some(id),
                event,
            } => replace_or_insert(
                &tx,
                acct,
                OutboxKind::EventEdit,
                &id.to_string(),
                event,
                None,
            )?,
            Action::EventDelete { id } => {
                let target = id.to_string();
                // Edits still queued for it are moot now.
                tx.execute(
                    "DELETE FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'event_edit'
                       AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')",
                    params![acct.hub, acct.channel, target],
                )?;
                insert(
                    &tx,
                    acct,
                    &new_key(),
                    OutboxKind::EventDelete,
                    &target,
                    "",
                    "",
                    None,
                    None,
                    "",
                )?
            }
            Action::TaskDone { task, done } => {
                replace_or_insert(&tx, acct, OutboxKind::TaskDone, task, "", Some(*done))?
            }
            Action::TaskCreate { task } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::TaskCreate,
                "",
                "",
                task,
                None,
                None,
                "",
            )?,
            Action::NoteSave {
                uuid: None,
                body,
                category,
            } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::NoteCreate,
                "",
                &category
                    .as_ref()
                    .map(|c| format!("#{c}"))
                    .unwrap_or_default(),
                body,
                None,
                None,
                "",
            )?,
            Action::NoteSave {
                uuid: Some(uuid),
                body,
                category,
            } => {
                let id = replace_or_insert(&tx, acct, OutboxKind::NoteEdit, uuid, body, None)?;
                // A coalesced edit without categories keeps a queued change.
                if let Some(c) = category {
                    let t = format!("#{c}");
                    tx.execute("UPDATE outbox SET title = ?2 WHERE id = ?1", params![id, t])?;
                }
                id
            }
            Action::CollSave {
                plural,
                uuid: None,
                page,
            } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::CollCreate,
                plural,
                "",
                page,
                None,
                None,
                "",
            )?,
            Action::CollSave {
                uuid: Some(uuid),
                page,
                ..
            } => replace_or_insert(&tx, acct, OutboxKind::CollEdit, uuid, page, None)?,
            Action::WikiSave {
                wiki,
                page,
                content,
                commit,
            } => {
                let id = replace_or_insert(
                    &tx,
                    acct,
                    OutboxKind::WikiSave,
                    &format!("{wiki}/{page}"),
                    content,
                    None,
                )?;
                tx.execute(
                    "UPDATE outbox SET title = ?2 WHERE id = ?1",
                    params![id, commit],
                )?;
                id
            }
            Action::WikiDelete { wiki, page } => {
                let target = format!("{wiki}/{page}");
                // Saves still queued for it are moot now.
                tx.execute(
                    "DELETE FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'wiki_save'
                       AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')",
                    params![acct.hub, acct.channel, target],
                )?;
                insert(
                    &tx,
                    acct,
                    &new_key(),
                    OutboxKind::WikiDelete,
                    &target,
                    "",
                    "",
                    None,
                    None,
                    "",
                )?
            }
            Action::PhotoEdit { id, field, value } => replace_or_insert(
                &tx,
                acct,
                OutboxKind::PhotoEdit,
                &format!("{id}/{field}"),
                value,
                None,
            )?,
            Action::PhotoDelete { id } => {
                // Edits still queued for it are moot now.
                tx.execute(
                    "DELETE FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'photo_edit'
                       AND substr(target, 1, length(?3) + 1) = ?3 || '/'
                       AND state IN ('pending', 'retry_wait', 'failed')",
                    params![acct.hub, acct.channel, id],
                )?;
                insert(
                    &tx,
                    acct,
                    &new_key(),
                    OutboxKind::PhotoDelete,
                    id,
                    "",
                    "",
                    None,
                    None,
                    "",
                )?
            }
            Action::BookmarkAdd { bookmark } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::BookmarkAdd,
                "",
                "",
                bookmark,
                None,
                None,
                "",
            )?,
            Action::BookmarkEdit { target, body } => {
                replace_or_insert(&tx, acct, OutboxKind::BookmarkEdit, target, body, None)?
            }
            Action::BookmarkDelete { target } => {
                // Edits still queued for it are moot now.
                tx.execute(
                    "DELETE FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'bookmark_edit'
                       AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')",
                    params![acct.hub, acct.channel, target],
                )?;
                insert(
                    &tx,
                    acct,
                    &new_key(),
                    OutboxKind::BookmarkDelete,
                    target,
                    "",
                    "",
                    None,
                    None,
                    "",
                )?
            }
            Action::SavedSearchAdd { label, params } => {
                replace_or_insert(&tx, acct, OutboxKind::SavedSearchAdd, label, params, None)?
            }
            Action::SavedSearchDelete { id } => replace_or_insert(
                &tx,
                acct,
                OutboxKind::SavedSearchDelete,
                &id.to_string(),
                "",
                None,
            )?,
            Action::NpAudience { audience } => replace_or_insert(
                &tx,
                acct,
                OutboxKind::NpAudience,
                "audience",
                audience,
                None,
            )?,
            Action::Setting { target, body } => {
                replace_or_insert(&tx, acct, OutboxKind::Setting, target, body, None)?
            }
            Action::ManageDefault { channel_id } => replace_or_insert(
                &tx,
                acct,
                OutboxKind::ManageDefault,
                "default",
                &channel_id.to_string(),
                None,
            )?,
            Action::Hub {
                create,
                method,
                path,
                body,
                label,
                forget,
            } => insert(
                &tx,
                acct,
                &new_key(),
                if *create {
                    OutboxKind::HubCreate
                } else {
                    OutboxKind::HubWrite
                },
                &format!("{method} {path}"),
                &format!("{label}\n{forget}"),
                body,
                None,
                None,
                "",
            )?,
            Action::Moderate { iid, approve } => replace_or_insert(
                &tx,
                acct,
                OutboxKind::Moderate,
                &iid.to_string(),
                if *approve { "approve" } else { "drop" },
                None,
            )?,
            Action::WikiCreate { name } => insert(
                &tx,
                acct,
                &new_key(),
                OutboxKind::WikiCreate,
                "",
                "",
                name,
                None,
                None,
                "",
            )?,
            Action::NoteDelete { uuid } | Action::CollDelete { uuid, .. } => {
                let (edit, kind, body) = match action {
                    Action::CollDelete { plural, .. } => {
                        ("coll_edit", OutboxKind::CollDelete, plural.as_str())
                    }
                    _ => ("note_edit", OutboxKind::NoteDelete, ""),
                };
                // Edits still queued for it are moot now.
                tx.execute(
                    "DELETE FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = ?4
                       AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')",
                    params![acct.hub, acct.channel, uuid, edit],
                )?;
                insert(&tx, acct, &new_key(), kind, uuid, "", body, None, None, "")?
            }
        };
        // Core drops a new item whose text matches one of ours from the last
        // minutes, unpublished drafts included: queued draft pushes and
        // deletes go first (flush deletes the hub copy of a sent draft).
        if matches!(
            action,
            Action::Post { .. }
                | Action::Dm { .. }
                | Action::NoteSave { .. }
                | Action::CollSave { .. }
                | Action::WikiSave { .. }
        ) {
            tx.execute(
                "UPDATE outbox SET depends_on = (SELECT MAX(id) FROM outbox
                    WHERE hub = ?2 AND channel = ?3 AND id != ?1
                      AND kind IN ('draft_save', 'draft_delete') AND state != 'sent')
                 WHERE id = ?1 AND depends_on IS NULL",
                params![id, acct.hub, acct.channel],
            )?;
        }
        if !files.is_empty() {
            tx.execute(
                "UPDATE outbox SET files = ?2 WHERE id = ?1",
                params![id, files],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// Rows ready to send now: due, and not waiting on an unsent parent post.
    pub fn due(&self, acct: &Account, now: i64) -> Result<Vec<OutboxRow>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM outbox o
             WHERE hub = ?1 AND channel = ?2 AND state IN ('pending', 'retry_wait', 'unknown')
               AND next_attempt_at <= ?3
               AND COALESCE((SELECT state FROM outbox p WHERE p.id = o.depends_on), 'sent') = 'sent'
             ORDER BY id"
        ))?;
        st.query_map(params![acct.hub, acct.channel, now], from_row)?
            .collect()
    }

    /// Earliest `next_attempt_at` of any row `due` could return, for the daemon's
    /// timer. Uses the same filter as `due`, or a reply stuck behind a failed post
    /// would look permanently due and spin the timer.
    pub fn next_due(&self, acct: &Account) -> Result<Option<i64>, Error> {
        self.conn.query_row(
            "SELECT MIN(next_attempt_at) FROM outbox o
             WHERE hub = ?1 AND channel = ?2 AND state IN ('pending', 'retry_wait', 'unknown')
               AND COALESCE((SELECT state FROM outbox p WHERE p.id = o.depends_on), 'sent') = 'sent'",
            params![acct.hub, acct.channel],
            |r| r.get(0),
        )
    }

    /// Atomically moves a row to `sending`; false if another flusher took it first.
    pub fn claim(&self, id: i64) -> Result<bool, Error> {
        let n = self.conn.execute(
            "UPDATE outbox SET state = 'sending', attempts = attempts + 1
             WHERE id = ?1 AND state IN ('pending', 'retry_wait', 'unknown')",
            params![id],
        )?;
        Ok(n == 1)
    }

    /// After a crash: a `sending` row may or may not have reached the server.
    pub fn recover_interrupted(&self) -> Result<usize, Error> {
        self.conn.execute(
            "UPDATE outbox SET state = CASE WHEN kind IN ('post', 'comment', 'draft_save') THEN 'unknown' ELSE 'pending' END
             WHERE state = 'sending'",
            [],
        )
    }

    /// Rewrites a row's target while it is being sent (a post records its
    /// uploaded attachments there, so a retry doesn't upload them again).
    /// Records upload progress (`OutboxRow::files`).
    pub fn set_files(&self, id: i64, files: &str) -> Result<(), Error> {
        self.conn.execute(
            "UPDATE outbox SET files = ?2 WHERE id = ?1",
            params![id, files],
        )?;
        Ok(())
    }

    pub fn set_target(&self, id: i64, target: &str) -> Result<(), Error> {
        self.conn.execute(
            "UPDATE outbox SET target = ?2 WHERE id = ?1",
            params![id, target],
        )?;
        Ok(())
    }

    pub fn set_retry(&self, id: i64, next_at: i64, error: &str) -> Result<(), Error> {
        self.set_state(id, OutboxState::RetryWait, next_at, error)
    }

    pub fn set_unknown(&self, id: i64, next_at: i64, error: &str) -> Result<(), Error> {
        self.set_state(id, OutboxState::Unknown, next_at, error)
    }

    /// Permanent failure: kept until the user retries or discards it.
    pub fn set_failed(&mut self, id: i64, error: &str) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE outbox SET state = 'failed', last_error = ?2 WHERE id = ?1",
            params![id, error],
        )?;
        set_local_state_of(&tx, id, "failed")?;
        tx.commit()
    }

    fn set_state(
        &self,
        id: i64,
        state: OutboxState,
        next_at: i64,
        error: &str,
    ) -> Result<(), Error> {
        self.conn.execute(
            "UPDATE outbox SET state = ?2, next_attempt_at = ?3, last_error = ?4 WHERE id = ?1",
            params![id, state.as_str(), next_at, error],
        )?;
        Ok(())
    }

    /// A post reached the server: swap the optimistic row for the server's and
    /// point queued replies at the real uuid.
    pub fn finish_post(&mut self, acct: &Account, id: i64, server: &ItemRow) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        let local: String =
            tx.query_row("SELECT local_uuid FROM outbox WHERE id = ?1", [id], |r| {
                r.get(0)
            })?;
        let to: String = tx.query_row("SELECT target FROM outbox WHERE id = ?1", [id], |r| {
            r.get(0)
        })?;
        delete_local(&tx, acct, &local)?;
        upsert(&tx, acct, server)?;
        for stream in post_streams(&to) {
            add_to_stream(&tx, acct, stream, &server.uuid)?;
        }
        tx.execute(
            "UPDATE outbox SET target = ?2 WHERE hub = ?3 AND channel = ?4 AND target = ?1",
            params![local, server.uuid, acct.hub, acct.channel],
        )?;
        tx.execute(
            "UPDATE items SET parent_mid = ?2, thr_parent = ?2
             WHERE hub = ?3 AND channel = ?4 AND parent_mid = '' AND uuid IN
               (SELECT local_uuid FROM outbox WHERE target = ?1)",
            params![server.uuid, server.mid, acct.hub, acct.channel],
        )?;
        sent(&tx, id, &server.uuid)?;
        tx.commit()
    }

    /// A comment reached the server.
    pub fn finish_comment(
        &mut self,
        acct: &Account,
        id: i64,
        uuid: &str,
        mid: &str,
    ) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE items SET uuid = ?3, mid = ?4, local_state = 'synced'
             WHERE hub = ?1 AND channel = ?2 AND uuid = (SELECT local_uuid FROM outbox WHERE id = ?5)",
            params![acct.hub, acct.channel, uuid, mid, id],
        )?;
        sent(&tx, id, uuid)?;
        tx.commit()
    }

    /// A reaction is in the desired state on the server.
    pub fn finish_react(
        &mut self,
        acct: &Account,
        id: i64,
        liked: bool,
        like_count: u32,
    ) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE items SET viewer_liked = ?3, like_count = ?4
             WHERE hub = ?1 AND channel = ?2 AND uuid = (SELECT target FROM outbox WHERE id = ?5)",
            params![acct.hub, acct.channel, liked, like_count, id],
        )?;
        sent(&tx, id, "")?;
        tx.commit()
    }

    /// A dislike or repeat is in the desired state on the server; `count` is
    /// the hub's fresh count.
    pub fn finish_reaction(
        &mut self,
        acct: &Account,
        id: i64,
        verb: Verb,
        on: bool,
        count: u32,
    ) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE items SET raw_json = json_set(raw_json,
                 ?3, json(CASE WHEN ?5 THEN 'true' ELSE 'false' END), ?4, ?6)
             WHERE hub = ?1 AND channel = ?2 AND json_valid(raw_json)
               AND uuid = (SELECT target FROM outbox WHERE id = ?7)",
            params![
                acct.hub,
                acct.channel,
                format!("$.{}", verb.flag()),
                format!("$.{}", verb.count()),
                on,
                count,
                id
            ],
        )?;
        sent(&tx, id, "")?;
        tx.commit()
    }

    /// An action with nothing to reconcile locally (mark-seen kinds) reached the hub.
    pub fn finish_simple(&mut self, id: i64) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        sent(&tx, id, "")?;
        tx.commit()
    }

    /// Everything not yet sent, oldest first (for the outbox view).
    pub fn outbox_open(&self, acct: &Account) -> Result<Vec<OutboxRow>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM outbox WHERE hub = ?1 AND channel = ?2 AND state != 'sent'
               AND kind NOT IN ('draft_save', 'draft_delete') ORDER BY id"
        ))?;
        st.query_map(params![acct.hub, acct.channel], from_row)?
            .collect()
    }

    /// Failed → pending, to be sent at the next flush.
    pub fn retry(&mut self, id: i64) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE outbox SET state = 'pending', attempts = 0, next_attempt_at = 0, last_error = ''
             WHERE id = ?1 AND state = 'failed'",
            params![id],
        )?;
        if n == 1 {
            set_local_state_of(&tx, id, "pending")?;
        }
        tx.commit()
    }

    /// Drops a queued or failed action. Text the user wrote goes to drafts first,
    /// and replies waiting on a discarded post are discarded with it. Rows that may
    /// already be on the server (`sending`, `unknown`) can't be discarded.
    pub fn discard(&mut self, acct: &Account, id: i64) -> Result<bool, Error> {
        let tx = self.conn.transaction()?;
        let ok = discard_one(&tx, acct, id)?;
        tx.commit()?;
        Ok(ok)
    }

    /// Removes `sent` rows older than `days`.
    pub fn prune_sent(&self, days: u32) -> Result<usize, Error> {
        self.conn.execute(
            "DELETE FROM outbox WHERE state = 'sent' AND created_at < datetime('now', ?1)",
            params![format!("-{days} days")],
        )
    }
}

/// Queues an absolute write, replacing one for the same target that hasn't
/// been sent yet (each send sets the whole state, so only the last counts).
pub(crate) fn replace_or_insert(
    tx: &Transaction,
    acct: &Account,
    kind: OutboxKind,
    target: &str,
    body: &str,
    desired: Option<bool>,
) -> Result<i64, Error> {
    let queued: Option<i64> = tx
        .query_row(
            "SELECT id FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = ?3
               AND target = ?4 AND state IN ('pending', 'retry_wait', 'failed')
             ORDER BY id DESC LIMIT 1",
            params![acct.hub, acct.channel, kind.as_str(), target],
            |r| r.get(0),
        )
        .optional()?;
    match queued {
        Some(id) => {
            tx.execute(
                "UPDATE outbox SET body = ?2, desired = ?3, state = 'pending', attempts = 0,
                    next_attempt_at = 0, last_error = '' WHERE id = ?1",
                params![id, body, desired],
            )?;
            Ok(id)
        }
        None => insert(
            tx,
            acct,
            &new_key(),
            kind,
            target,
            "",
            body,
            desired,
            None,
            "",
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn insert(
    tx: &Transaction,
    acct: &Account,
    key: &str,
    kind: OutboxKind,
    target: &str,
    title: &str,
    body: &str,
    desired: Option<bool>,
    depends_on: Option<i64>,
    local_uuid: &str,
) -> Result<i64, Error> {
    tx.execute(
        "INSERT INTO outbox (hub, channel, idempotency_key, kind, target, title, body, desired,
            depends_on, local_uuid)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            acct.hub,
            acct.channel,
            key,
            kind.as_str(),
            target,
            title,
            body,
            desired,
            depends_on,
            local_uuid
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Optimistic row for a queued post or comment, authored by the account itself.
fn local_item(
    tx: &Transaction,
    acct: &Account,
    uuid: &str,
    title: &str,
    body: &str,
    parent_mid: &str,
    flags: &str,
) -> Result<ItemRow, Error> {
    let name: String = tx
        .query_row(
            "SELECT display_name FROM accounts WHERE hub = ?1 AND channel = ?2",
            params![acct.hub, acct.channel],
            |r| r.get(0),
        )
        .optional()?
        .filter(|n: &String| !n.is_empty())
        .unwrap_or_else(|| acct.channel.clone());
    let host = acct.hub.split("://").nth(1).unwrap_or(&acct.hub);
    let now = now_utc(tx)?;
    Ok(ItemRow {
        uuid: uuid.into(),
        parent_mid: parent_mid.into(),
        thr_parent: parent_mid.into(),
        created: now.clone(),
        edited: now.clone(),
        commented: now,
        title: title.into(),
        body: body.into(),
        mimetype: "text/bbcode".into(),
        author_name: name,
        author_addr: format!("{}@{host}", acct.channel),
        flags: flags.into(),
        raw_json: "{}".into(),
        local_state: "pending".into(),
        ..Default::default()
    })
}

/// Adjusts the thread top's reply count (and activity time when adding). The
/// top is found by `root_mid`, or by uuid when the parent is a queued post
/// (no mid yet).
fn bump_thread(
    tx: &Transaction,
    acct: &Account,
    root_mid: &str,
    parent_uuid: &str,
    by: i64,
) -> Result<(), Error> {
    let (col, val) = if root_mid.is_empty() {
        ("uuid", parent_uuid)
    } else {
        ("mid", root_mid)
    };
    let activity = if by > 0 {
        ", commented = datetime('now')"
    } else {
        ""
    };
    tx.execute(
        &format!(
            "UPDATE items SET comment_count = MAX(0, comment_count + ?4){activity}
             WHERE hub = ?1 AND channel = ?2 AND {col} = ?3"
        ),
        params![acct.hub, acct.channel, val, by],
    )?;
    Ok(())
}

fn mark_local(tx: &Transaction, acct: &Account, uuid: &str, state: &str) -> Result<(), Error> {
    tx.execute(
        "UPDATE items SET local_state = ?4 WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
        params![acct.hub, acct.channel, uuid, state],
    )?;
    Ok(())
}

fn set_local_state_of(tx: &Transaction, id: i64, state: &str) -> Result<(), Error> {
    tx.execute(
        "UPDATE items SET local_state = ?2
         WHERE (hub, channel, uuid) = (SELECT hub, channel, local_uuid FROM outbox WHERE id = ?1)",
        params![id, state],
    )?;
    Ok(())
}

fn delete_local(tx: &Transaction, acct: &Account, uuid: &str) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM items WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
        params![acct.hub, acct.channel, uuid],
    )?;
    tx.execute(
        "DELETE FROM streams WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
        params![acct.hub, acct.channel, uuid],
    )?;
    Ok(())
}

pub(crate) fn sent(tx: &Transaction, id: i64, server_ref: &str) -> Result<(), Error> {
    tx.execute(
        "UPDATE outbox SET state = 'sent', server_ref = ?2, last_error = '' WHERE id = ?1",
        params![id, server_ref],
    )?;
    Ok(())
}

fn discard_one(tx: &Transaction, acct: &Account, id: i64) -> Result<bool, Error> {
    let Some(row) = tx
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM outbox WHERE id = ?1 AND hub = ?2 AND channel = ?3
                   AND state IN ('pending', 'retry_wait', 'failed')"
            ),
            params![id, acct.hub, acct.channel],
            from_row,
        )
        .optional()?
    else {
        return Ok(false);
    };
    let dependents: Vec<i64> = tx
        .prepare("SELECT id FROM outbox WHERE depends_on = ?1")?
        .query_map([id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for d in dependents {
        discard_one(tx, acct, d)?;
    }
    match row.kind {
        OutboxKind::Post | OutboxKind::Comment => {
            // Never lose typed text: append to the draft for the same target.
            // A DM's composer slot is `dm:` + its recipients (`tui/recipients.rs`).
            let draft_target = match row.kind {
                OutboxKind::Post if !row.target.starts_with('[') => String::new(),
                OutboxKind::Post => format!("dm:{}", dm_recipients(&row.target)),
                _ => row.target.clone(),
            };
            let text = if row.title.is_empty() {
                row.body.clone()
            } else {
                format!("{}\n\n{}", row.title, row.body)
            };
            tx.execute(
                "INSERT INTO drafts (hub, channel, target, body) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (hub, channel, target) DO UPDATE SET
                    body = drafts.body || char(10) || char(10) || excluded.body,
                    updated_at = datetime('now')",
                params![acct.hub, acct.channel, draft_target, text],
            )?;
            crate::drafts::touch(tx, acct, &draft_target)?;
            if row.kind == OutboxKind::Comment {
                let root_mid: String = tx
                    .query_row(
                        "SELECT parent_mid FROM items WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
                        params![acct.hub, acct.channel, row.local_uuid],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or_default();
                bump_thread(tx, acct, &root_mid, &row.target, -1)?;
            }
            delete_local(tx, acct, &row.local_uuid)?;
        }
        OutboxKind::React => {
            // Undo the optimistic like; the next pull brings the server's truth anyway.
            if let Some(want) = row.desired {
                tx.execute(
                    "UPDATE items SET viewer_liked = ?4,
                        like_count = MAX(0, like_count + CASE WHEN ?4 THEN 1 ELSE -1 END)
                     WHERE hub = ?1 AND channel = ?2 AND uuid = ?3 AND viewer_liked = ?5",
                    params![acct.hub, acct.channel, row.target, !want, want],
                )?;
            }
        }
        OutboxKind::Dislike | OutboxKind::Repeat => {
            if let (Some(want), Some(verb)) = (row.desired, row.kind.verb()) {
                set_reaction(tx, acct, &row.target, verb, !want)?;
            }
        }
        OutboxKind::Star => {
            if let Some(want) = row.desired {
                set_starred(tx, acct, &row.target, !want)?;
            }
        }
        // The next poll / refresh restores the hub's state.
        OutboxKind::NotifySeen
        | OutboxKind::NotifyAllSeen
        | OutboxKind::Connect
        | OutboxKind::Approve
        | OutboxKind::Chat
        | OutboxKind::WidgetSlot
        | OutboxKind::EventCreate
        | OutboxKind::EventEdit
        | OutboxKind::EventDelete
        | OutboxKind::TaskDone
        | OutboxKind::TaskCreate
        | OutboxKind::NoteCreate
        | OutboxKind::NoteEdit
        | OutboxKind::NoteDelete
        | OutboxKind::CollCreate
        | OutboxKind::CollEdit
        | OutboxKind::CollDelete
        | OutboxKind::WikiSave
        | OutboxKind::WikiDelete
        | OutboxKind::WikiCreate
        | OutboxKind::PhotoEdit
        | OutboxKind::PhotoDelete
        | OutboxKind::BookmarkAdd
        | OutboxKind::BookmarkEdit
        | OutboxKind::BookmarkDelete
        | OutboxKind::SavedSearchAdd
        | OutboxKind::SavedSearchDelete
        | OutboxKind::NpAudience
        | OutboxKind::Setting
        | OutboxKind::ManageDefault
        | OutboxKind::Moderate
        | OutboxKind::HubWrite
        | OutboxKind::HubCreate
        | OutboxKind::MxSend
        | OutboxKind::DraftSave
        | OutboxKind::DraftDelete => {}
    }
    tx.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::items::tests::item;
    use crate::tests::acct;

    fn store_with_post() -> Store {
        let mut s = Store::open_in_memory().unwrap();
        s.add_account(&acct(), "Alice").unwrap();
        s.upsert_stream(&acct(), "network", &[item("p1", "2026-01-01 00:00:00", 0)])
            .unwrap();
        s
    }

    fn post(body: &str) -> Action {
        Action::Post {
            title: String::new(),
            body: body.into(),
            opts: String::new(),
        }
    }

    #[test]
    fn note_edits_coalesce_and_a_delete_drops_them() {
        let mut s = store_with_post();
        let a = acct();
        let edit = |b: &str| Action::NoteSave {
            uuid: Some("n1".into()),
            body: b.into(),
            category: None,
        };
        let e = s.enqueue(&a, &edit("a")).unwrap();
        assert_eq!(s.enqueue(&a, &edit("b")).unwrap(), e);
        let new = Action::NoteSave {
            uuid: None,
            body: "fresh".into(),
            category: None,
        };
        s.enqueue(&a, &new).unwrap();
        s.enqueue(&a, &Action::NoteDelete { uuid: "n1".into() })
            .unwrap();
        let kinds: Vec<_> = s.outbox_open(&a).unwrap().iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [OutboxKind::NoteCreate, OutboxKind::NoteDelete]);
        assert!(!OutboxKind::NoteCreate.is_idempotent());
        assert!(OutboxKind::NoteEdit.is_idempotent());
    }

    #[test]
    fn page_edits_coalesce_and_a_delete_drops_only_its_own() {
        let mut s = store_with_post();
        let a = acct();
        let save = |uuid: Option<&str>, b: &str| Action::CollSave {
            plural: "articles".into(),
            uuid: uuid.map(Into::into),
            page: b.into(),
        };
        let e = s.enqueue(&a, &save(Some("u1"), "a")).unwrap();
        assert_eq!(s.enqueue(&a, &save(Some("u1"), "b")).unwrap(), e);
        s.enqueue(&a, &save(None, "new")).unwrap();
        // A note's edit with the same uuid isn't the page's.
        s.enqueue(
            &a,
            &Action::NoteSave {
                uuid: Some("u1".into()),
                body: "n".into(),
                category: None,
            },
        )
        .unwrap();
        s.enqueue(
            &a,
            &Action::CollDelete {
                plural: "articles".into(),
                uuid: "u1".into(),
            },
        )
        .unwrap();
        let open = s.outbox_open(&a).unwrap();
        let kinds: Vec<_> = open.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            [
                OutboxKind::CollCreate,
                OutboxKind::NoteEdit,
                OutboxKind::CollDelete
            ]
        );
        assert_eq!(open[0].target, "articles");
        assert_eq!(open[2].body, "articles");
        assert!(!OutboxKind::CollCreate.is_idempotent());
        assert_eq!(OutboxKind::parse("coll_edit"), OutboxKind::CollEdit);
    }

    #[test]
    fn wiki_saves_coalesce_and_a_delete_drops_them() {
        let mut s = store_with_post();
        let a = acct();
        let save = |c: &str| Action::WikiSave {
            wiki: "w".into(),
            page: "P".into(),
            content: c.into(),
            commit: String::new(),
        };
        let e = s.enqueue(&a, &save("a")).unwrap();
        assert_eq!(s.enqueue(&a, &save("b")).unwrap(), e);
        s.enqueue(
            &a,
            &Action::WikiDelete {
                wiki: "w".into(),
                page: "P".into(),
            },
        )
        .unwrap();
        let open = s.outbox_open(&a).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            (open[0].kind, open[0].target.as_str()),
            (OutboxKind::WikiDelete, "w/P")
        );
        assert!(OutboxKind::WikiSave.is_idempotent() && !OutboxKind::WikiCreate.is_idempotent());
    }

    #[test]
    fn bookmark_edits_coalesce_and_a_delete_drops_them() {
        let mut s = store_with_post();
        let a = acct();
        let edit = |t: &str, b: &str| Action::BookmarkEdit {
            target: t.into(),
            body: b.into(),
        };
        let e = s.enqueue(&a, &edit("7", "a")).unwrap();
        assert_eq!(s.enqueue(&a, &edit("7", "b")).unwrap(), e);
        s.enqueue(&a, &edit("folder/7", "f")).unwrap();
        s.enqueue(&a, &Action::BookmarkDelete { target: "7".into() })
            .unwrap();
        let open: Vec<_> = s
            .outbox_open(&a)
            .unwrap()
            .into_iter()
            .map(|r| (r.kind, r.target))
            .collect();
        assert_eq!(
            open,
            [
                (OutboxKind::BookmarkEdit, "folder/7".to_owned()),
                (OutboxKind::BookmarkDelete, "7".to_owned())
            ]
        );
    }

    #[test]
    fn photo_edits_coalesce_per_field_and_a_delete_drops_them() {
        let mut s = store_with_post();
        let a = acct();
        let edit = |f: &str, v: &str| Action::PhotoEdit {
            id: "p1".into(),
            field: f.into(),
            value: v.into(),
        };
        let t = s.enqueue(&a, &edit("title", "a")).unwrap();
        assert_eq!(s.enqueue(&a, &edit("title", "b")).unwrap(), t);
        s.enqueue(&a, &edit("description", "d")).unwrap();
        let other = Action::PhotoEdit {
            id: "p10".into(),
            field: "title".into(),
            value: "x".into(),
        };
        s.enqueue(&a, &other).unwrap();
        assert_eq!(s.outbox_open(&a).unwrap().len(), 3);
        s.enqueue(&a, &Action::PhotoDelete { id: "p1".into() })
            .unwrap();
        let open = s.outbox_open(&a).unwrap();
        let t: Vec<_> = open.iter().map(|r| (r.kind, r.target.as_str())).collect();
        assert_eq!(
            t,
            [
                (OutboxKind::PhotoEdit, "p10/title"),
                (OutboxKind::PhotoDelete, "p1")
            ]
        );
    }

    #[test]
    fn calendar_writes_coalesce_and_a_delete_drops_queued_edits() {
        let mut s = store_with_post();
        let a = acct();
        let edit = |t: &str| Action::EventSave {
            id: Some(5),
            event: t.into(),
        };
        let e = s.enqueue(&a, &edit("{\"title\":\"a\"}")).unwrap();
        assert_eq!(s.enqueue(&a, &edit("{\"title\":\"b\"}")).unwrap(), e);
        s.enqueue(&a, &Action::EventDelete { id: 5 }).unwrap();
        let open = s.outbox_open(&a).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].kind, OutboxKind::EventDelete);
        let task = "{\"source\":\"channel\",\"id\":3}";
        let t = s
            .enqueue(
                &a,
                &Action::TaskDone {
                    task: task.into(),
                    done: true,
                },
            )
            .unwrap();
        let t2 = s
            .enqueue(
                &a,
                &Action::TaskDone {
                    task: task.into(),
                    done: false,
                },
            )
            .unwrap();
        assert_eq!(t, t2);
        let row = s
            .outbox_open(&a)
            .unwrap()
            .into_iter()
            .find(|r| r.id == t)
            .unwrap();
        assert_eq!(row.desired, Some(false));
        assert!(!OutboxKind::EventCreate.is_idempotent());
    }

    #[test]
    fn widget_slot_edits_coalesce_and_update_the_local_layout() {
        let mut s = store_with_post();
        let a = acct();
        let edit = |entries: &str, layout: &str| Action::WidgetSlot {
            target: "network/right".into(),
            entries: entries.into(),
            layout: layout.into(),
        };
        let id = s.enqueue(&a, &edit("[\"a\"]", "L1")).unwrap();
        assert_eq!(s.enqueue(&a, &edit("null", "L2")).unwrap(), id);
        let open = s.outbox_open(&a).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].kind, OutboxKind::WidgetSlot);
        assert_eq!(open[0].body, "null");
        assert_eq!(s.doc(&a, "widget_layout").unwrap().unwrap().0, "L2");
    }

    #[test]
    fn post_is_optimistic_then_replaced_by_server_row() {
        let mut s = store_with_post();
        let a = acct();
        let id = s.enqueue(&a, &post("hello")).unwrap();
        let feed = s.stream(&a, "network", 10, 0).unwrap();
        assert_eq!(feed[0].body, "hello");
        assert_eq!(feed[0].local_state, "pending");
        assert_eq!(feed[0].author_name, "Alice");
        assert_eq!(feed[0].author_addr, "alice@hub.example");

        let due = s.due(&a, 0).unwrap();
        assert_eq!(due.len(), 1);
        assert!(s.claim(id).unwrap());
        assert!(!s.claim(id).unwrap(), "a second flusher must not claim it");

        let server = item("srv", "2026-05-01 00:00:00", 0);
        s.finish_post(&a, id, &server).unwrap();
        let uuids: Vec<_> = s
            .stream(&a, "network", 10, 0)
            .unwrap()
            .into_iter()
            .map(|r| r.uuid)
            .collect();
        assert_eq!(uuids, ["srv", "p1"]);
        assert!(s.outbox_open(&a).unwrap().is_empty());
    }

    #[test]
    fn reply_to_queued_post_waits_and_follows_the_real_uuid() {
        let mut s = store_with_post();
        let a = acct();
        let pid = s.enqueue(&a, &post("parent")).unwrap();
        let local = s.outbox_open(&a).unwrap()[0].local_uuid.clone();
        let cid = s
            .enqueue(
                &a,
                &Action::Comment {
                    parent: local.clone(),
                    body: "child".into(),
                },
            )
            .unwrap();
        assert_eq!(s.item(&a, &local).unwrap().unwrap().comment_count, 1);
        assert_eq!(
            s.due(&a, 0)
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            [pid]
        );

        assert!(s.claim(pid).unwrap());
        s.finish_post(&a, pid, &item("srv", "2026-05-01 00:00:00", 0))
            .unwrap();
        let due = s.due(&a, 0).unwrap();
        assert_eq!(
            due.iter()
                .map(|r| (r.id, r.target.as_str()))
                .collect::<Vec<_>>(),
            [(cid, "srv")]
        );

        assert!(s.claim(cid).unwrap());
        s.finish_comment(&a, cid, "c-srv", "https://hub.example/item/c-srv")
            .unwrap();
        let c = s.item(&a, "c-srv").unwrap().unwrap();
        assert_eq!(
            (c.local_state.as_str(), c.parent_mid.as_str()),
            ("synced", "https://hub.example/item/srv")
        );
    }

    #[test]
    fn reply_to_a_comment_stays_in_its_thread() {
        let mut s = store_with_post(); // p1, mid https://hub.example/item/p1
        let a = acct();
        let root_mid = "https://hub.example/item/p1";
        let c1 = ItemRow {
            uuid: "c1".into(),
            mid: "https://hub.example/item/c1".into(),
            parent_mid: root_mid.into(),
            thr_parent: root_mid.into(),
            ..item("c1", "2026-01-01 01:00:00", 0)
        };
        s.replace_thread(&a, root_mid, &[c1]).unwrap();
        let id = s
            .enqueue(
                &a,
                &Action::Comment {
                    parent: "c1".into(),
                    body: "re: c1".into(),
                },
            )
            .unwrap();
        let local = s.outbox_open(&a).unwrap()[0].local_uuid.clone();
        let r = s.item(&a, &local).unwrap().unwrap();
        assert_eq!(r.parent_mid, root_mid, "thread top, like the hub");
        assert_eq!(
            r.thr_parent, "https://hub.example/item/c1",
            "the comment replied to"
        );
        assert_eq!(s.thread(&a, root_mid).unwrap().len(), 2);
        assert_eq!(
            s.item(&a, "p1").unwrap().unwrap().comment_count,
            1,
            "counted on the top"
        );
        assert!(s.discard(&a, id).unwrap());
        assert_eq!(s.item(&a, "p1").unwrap().unwrap().comment_count, 0);
    }

    #[test]
    fn reactions_coalesce_and_survive_a_pull() {
        let mut s = store_with_post();
        let a = acct();
        let like = |l| Action::React {
            target: "p1".into(),
            like: l,
        };
        let id = s.enqueue(&a, &like(true)).unwrap();
        assert_eq!(s.enqueue(&a, &like(false)).unwrap(), id);
        assert_eq!(s.enqueue(&a, &like(true)).unwrap(), id);
        assert_eq!(s.outbox_open(&a).unwrap().len(), 1);
        let p = s.item(&a, "p1").unwrap().unwrap();
        assert_eq!((p.viewer_liked, p.like_count), (true, 1));

        // A pull before the flush must not undo the optimistic like.
        s.upsert_stream(&a, "network", &[item("p1", "2026-01-01 00:00:00", 0)])
            .unwrap();
        let p = s.item(&a, "p1").unwrap().unwrap();
        assert_eq!((p.viewer_liked, p.like_count), (true, 1));

        assert!(s.claim(id).unwrap());
        s.finish_react(&a, id, true, 5).unwrap();
        let p = s.item(&a, "p1").unwrap().unwrap();
        assert_eq!((p.viewer_liked, p.like_count), (true, 5));
    }

    #[test]
    fn a_star_sets_the_flag_survives_a_pull_and_undoes_on_discard() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        s.add_account(&a, "Alice").unwrap();
        let mut p1 = item("p1", "2026-01-01 00:00:00", 0);
        p1.flags = r#"["unseen"]"#.into();
        p1.raw_json = r#"{"flags":["unseen"]}"#.into();
        s.upsert_stream(&a, "network", &[p1.clone()]).unwrap();
        let flags = |s: &Store| -> (String, String) {
            s.conn
                .query_row(
                    "SELECT flags, json_extract(raw_json, '$.flags') FROM items WHERE uuid = 'p1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        let star = |on| Action::Star {
            target: "p1".into(),
            on,
        };
        let on = || {
            (
                r#"["unseen","starred"]"#.to_owned(),
                r#"["unseen","starred"]"#.to_owned(),
            )
        };
        let off = || (r#"["unseen"]"#.to_owned(), r#"["unseen"]"#.to_owned());

        let id = s.enqueue(&a, &star(true)).unwrap();
        assert_eq!(flags(&s), on());
        assert_eq!(s.enqueue(&a, &star(true)).unwrap(), id, "coalesces");
        assert_eq!(flags(&s), on(), "no second copy");

        s.upsert_stream(&a, "network", &[p1]).unwrap();
        assert_eq!(flags(&s), on(), "a pull before the flush keeps it");

        assert!(s.discard(&a, id).unwrap());
        assert_eq!(flags(&s), off(), "discard undoes it");
    }

    #[test]
    fn dislikes_and_repeats_live_in_the_item_json() {
        let mut s = store_with_post();
        let a = acct();
        let state = |s: &Store| -> (Option<bool>, Option<i64>) {
            s.conn
                .query_row(
                    "SELECT json_extract(raw_json, '$.viewer_repeated'),
                            json_extract(raw_json, '$.announce_count')
                     FROM items WHERE uuid = 'p1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        let rep = |on| Action::Reaction {
            target: "p1".into(),
            verb: Verb::Repeat,
            on,
        };
        let id = s.enqueue(&a, &rep(true)).unwrap();
        assert_eq!(state(&s), (Some(true), Some(1)));
        // A dislike is its own row; a second repeat coalesces.
        let d = Action::Reaction {
            target: "p1".into(),
            verb: Verb::Dislike,
            on: true,
        };
        assert_ne!(s.enqueue(&a, &d).unwrap(), id);
        assert_eq!(s.enqueue(&a, &rep(true)).unwrap(), id);
        assert_eq!(state(&s), (Some(true), Some(1)), "already on: no change");

        // A pull before the flush keeps it.
        s.upsert_stream(&a, "network", &[item("p1", "2026-01-01 00:00:00", 0)])
            .unwrap();
        assert_eq!(state(&s), (Some(true), Some(1)));

        assert!(s.discard(&a, id).unwrap());
        assert_eq!(state(&s), (Some(false), Some(0)), "discard undoes it");

        let id = s.enqueue(&a, &rep(true)).unwrap();
        assert!(s.claim(id).unwrap());
        s.finish_reaction(&a, id, Verb::Repeat, true, 4).unwrap();
        assert_eq!(state(&s), (Some(true), Some(4)), "the hub's count wins");
    }

    #[test]
    fn failure_retry_and_discard_keep_the_text() {
        let mut s = store_with_post();
        let a = acct();
        let pid = s.enqueue(&a, &post("lost?")).unwrap();
        let local = s.outbox_open(&a).unwrap()[0].local_uuid.clone();
        s.enqueue(
            &a,
            &Action::Comment {
                parent: local.clone(),
                body: "reply".into(),
            },
        )
        .unwrap();

        assert!(s.claim(pid).unwrap());
        s.set_failed(pid, "rejected (400): body is required")
            .unwrap();
        assert_eq!(s.item(&a, &local).unwrap().unwrap().local_state, "failed");
        s.retry(pid).unwrap();
        assert_eq!(s.item(&a, &local).unwrap().unwrap().local_state, "pending");

        s.save_draft(&a, "", "older draft").unwrap();
        assert!(s.discard(&a, pid).unwrap());
        assert!(
            s.outbox_open(&a).unwrap().is_empty(),
            "dependent reply is discarded too"
        );
        assert!(s.item(&a, &local).unwrap().is_none());
        assert_eq!(s.draft(&a, "").unwrap().unwrap(), "older draft\n\nlost?");
        assert_eq!(s.draft(&a, &local).unwrap().unwrap(), "reply");
    }

    #[test]
    fn sending_and_unknown_rows_cannot_be_discarded_and_recover_after_crash() {
        let mut s = store_with_post();
        let a = acct();
        let pid = s.enqueue(&a, &post("x")).unwrap();
        let rid = s
            .enqueue(
                &a,
                &Action::React {
                    target: "p1".into(),
                    like: true,
                },
            )
            .unwrap();
        assert!(s.claim(pid).unwrap() && s.claim(rid).unwrap());
        assert!(!s.discard(&a, pid).unwrap());
        assert_eq!(s.recover_interrupted().unwrap(), 2);
        let states: Vec<_> = s
            .outbox_open(&a)
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.state))
            .collect();
        assert_eq!(
            states,
            [(pid, OutboxState::Unknown), (rid, OutboxState::Pending)]
        );
    }

    #[test]
    fn backoff_hides_rows_until_due_and_drafts_roundtrip() {
        let mut s = store_with_post();
        let a = acct();
        let id = s.enqueue(&a, &post("x")).unwrap();
        assert!(s.claim(id).unwrap());
        s.set_retry(id, 1_000, "server error 502").unwrap();
        assert!(s.due(&a, 999).unwrap().is_empty());
        assert_eq!(s.due(&a, 1_000).unwrap().len(), 1);
        assert_eq!(s.next_due(&a).unwrap(), Some(1_000));

        s.save_draft(&a, "p1", "half a reply").unwrap();
        assert_eq!(s.draft(&a, "p1").unwrap().as_deref(), Some("half a reply"));
        s.save_draft(&a, "p1", "  ").unwrap();
        assert_eq!(s.draft(&a, "p1").unwrap(), None);
        s.save_draft(&a, "", "new post").unwrap();
        s.save_draft(&a, "#title", "a title").unwrap();
        assert_eq!(
            s.drafts(&a).unwrap(),
            [(String::new(), "new post".to_owned(), "post:new".to_owned())],
            "titles aren't listed on their own"
        );
    }
}
