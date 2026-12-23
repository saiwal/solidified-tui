//! SQLite schema, migrations, outbox, cursors and FTS5 search.
//!
//! Knows nothing about the HTTP API: callers map API models to the row types here.

mod chat;
mod connections;
mod drafts;
mod files;
mod items;
mod notifications;
mod outbox;

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

pub use chat::{ChatMessageRow, ChatRoomRow};
pub use connections::ConnectionRow;
pub use drafts::{DRAFT_TYPES, DraftPush, DraftRow, scope_of, slot_of};
pub use files::{FileState, RootStatus};
pub use items::{ItemRow, Sort};
pub use notifications::{NotificationRow, notify_key, outbox_failed_key};
pub use outbox::{Action, OutboxKind, OutboxRow, OutboxState, Verb, dm_recipients};
pub use rusqlite::Error;

/// Schema migrations, applied in order; `PRAGMA user_version` = number applied.
/// Never edit a released entry: append a new one.
const MIGRATIONS: &[&str] = &[
    // 1: accounts, cached items, stream membership.
    "CREATE TABLE accounts (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        display_name TEXT NOT NULL DEFAULT '',
        added_at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (hub, channel)
    );
    CREATE TABLE items (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        uuid TEXT NOT NULL,
        mid TEXT NOT NULL,
        parent_mid TEXT NOT NULL,
        thr_parent TEXT NOT NULL,
        created TEXT NOT NULL,
        edited TEXT NOT NULL,
        commented TEXT NOT NULL,
        title TEXT NOT NULL,
        body TEXT NOT NULL,
        mimetype TEXT NOT NULL,
        author_name TEXT NOT NULL,
        author_addr TEXT NOT NULL,
        comment_count INTEGER NOT NULL,
        like_count INTEGER NOT NULL,
        flags TEXT NOT NULL,
        raw_json TEXT NOT NULL,
        fetched_at TEXT NOT NULL DEFAULT (datetime('now')),
        local_state TEXT NOT NULL DEFAULT 'synced',
        PRIMARY KEY (hub, channel, uuid)
    );
    CREATE TABLE streams (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        stream TEXT NOT NULL,
        uuid TEXT NOT NULL,
        PRIMARY KEY (hub, channel, stream, uuid)
    );",
    // 2: outbox (SYNC-DESIGN A2), drafts, viewer like state.
    "ALTER TABLE items ADD COLUMN viewer_liked INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE outbox (
        id INTEGER PRIMARY KEY,
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        idempotency_key TEXT NOT NULL UNIQUE,
        kind TEXT NOT NULL,
        target TEXT NOT NULL DEFAULT '',
        title TEXT NOT NULL DEFAULT '',
        body TEXT NOT NULL DEFAULT '',
        desired INTEGER,
        depends_on INTEGER REFERENCES outbox (id) ON DELETE SET NULL,
        local_uuid TEXT NOT NULL DEFAULT '',
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        attempts INTEGER NOT NULL DEFAULT 0,
        next_attempt_at INTEGER NOT NULL DEFAULT 0,
        state TEXT NOT NULL DEFAULT 'pending',
        last_error TEXT NOT NULL DEFAULT '',
        server_ref TEXT NOT NULL DEFAULT ''
    );
    CREATE INDEX outbox_due ON outbox (hub, channel, state, next_attempt_at);
    CREATE TABLE drafts (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        target TEXT NOT NULL,
        body TEXT NOT NULL,
        updated_at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (hub, channel, target)
    );",
    // 3: hub notifications and the desktop-alert dedupe table (SYNC-DESIGN A4).
    "CREATE TABLE notifications (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        notify_id INTEGER NOT NULL,
        name TEXT NOT NULL,
        url TEXT NOT NULL,
        photo TEXT NOT NULL,
        when_text TEXT NOT NULL,
        message TEXT NOT NULL,
        link TEXT NOT NULL,
        b64mid TEXT NOT NULL,
        seen INTEGER NOT NULL,
        fetched_at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (hub, channel, notify_id)
    );
    CREATE TABLE notified (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        key TEXT NOT NULL,
        at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (hub, channel, key)
    );",
    // 4: file sync (SYNC-DESIGN B1). `root` identifies a configured sync root.
    "CREATE TABLE file_state (
        root TEXT NOT NULL,
        key TEXT NOT NULL,
        path TEXT NOT NULL,
        remote_path TEXT NOT NULL,
        is_dir INTEGER NOT NULL,
        remote_id TEXT NOT NULL DEFAULT '',
        remote_size INTEGER NOT NULL DEFAULT 0,
        remote_mtime INTEGER NOT NULL DEFAULT 0,
        local_size INTEGER NOT NULL DEFAULT 0,
        local_mtime INTEGER NOT NULL DEFAULT 0,
        local_hash TEXT NOT NULL DEFAULT '',
        state TEXT NOT NULL DEFAULT 'synced',
        error TEXT NOT NULL DEFAULT '',
        retry_at INTEGER NOT NULL DEFAULT 0,
        has_base INTEGER NOT NULL DEFAULT 1,
        last_synced TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (root, key)
    );
    CREATE TABLE file_roots (
        root TEXT PRIMARY KEY,
        at INTEGER NOT NULL,
        summary TEXT NOT NULL,
        held_deletes INTEGER NOT NULL,
        error TEXT NOT NULL
    );",
    // 5: connections cache, and the per-resource sync cursors (SYNC-DESIGN A1).
    "CREATE TABLE connections (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        id INTEGER NOT NULL,
        name TEXT NOT NULL,
        address TEXT NOT NULL,
        url TEXT NOT NULL,
        photo TEXT NOT NULL,
        network TEXT NOT NULL,
        is_forum INTEGER NOT NULL,
        connected TEXT NOT NULL,
        role TEXT NOT NULL,
        pending INTEGER NOT NULL,
        status TEXT NOT NULL,
        unreachable INTEGER NOT NULL,
        PRIMARY KEY (hub, channel, id)
    );
    CREATE TABLE cursors (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        resource TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (hub, channel, resource)
    );",
    // 6: chat (rooms of our own channel).
    "CREATE TABLE chat_rooms (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        id INTEGER NOT NULL,
        name TEXT NOT NULL,
        expire INTEGER NOT NULL,
        in_room INTEGER NOT NULL,
        presence TEXT NOT NULL DEFAULT '',
        me TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (hub, channel, id)
    );
    CREATE TABLE chat_messages (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        room INTEGER NOT NULL,
        id INTEGER NOT NULL,
        body TEXT NOT NULL,
        created TEXT NOT NULL,
        author_name TEXT NOT NULL,
        author_hash TEXT NOT NULL,
        PRIMARY KEY (hub, channel, room, id)
    );",
    // 7: offline full-text search over cached items. A standalone FTS table
    // keyed by (hub, channel, uuid), not external content: `items` has no
    // INTEGER PRIMARY KEY, so its rowids may change on VACUUM.
    // ponytail: the triggers' deletes scan items_fts by uuid (UNINDEXED);
    // fine for a cache of thousands, add a uuid→rowid map if it grows to 100k+.
    "CREATE VIRTUAL TABLE items_fts USING fts5(
        hub UNINDEXED, channel UNINDEXED, uuid UNINDEXED, title, body, author_name,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    INSERT INTO items_fts (hub, channel, uuid, title, body, author_name)
        SELECT hub, channel, uuid, title, body, author_name FROM items;
    CREATE TRIGGER items_fts_insert AFTER INSERT ON items BEGIN
        INSERT INTO items_fts (hub, channel, uuid, title, body, author_name)
        VALUES (new.hub, new.channel, new.uuid, new.title, new.body, new.author_name);
    END;
    CREATE TRIGGER items_fts_delete AFTER DELETE ON items BEGIN
        DELETE FROM items_fts
        WHERE hub = old.hub AND channel = old.channel AND uuid = old.uuid;
    END;
    CREATE TRIGGER items_fts_update AFTER UPDATE OF title, body, author_name ON items
    WHEN old.title IS NOT new.title OR old.body IS NOT new.body
      OR old.author_name IS NOT new.author_name BEGIN
        UPDATE items_fts SET title = new.title, body = new.body, author_name = new.author_name
        WHERE hub = new.hub AND channel = new.channel AND uuid = new.uuid;
    END;",
    // 8: small hub documents kept as JSON (nav, widget layout).
    "CREATE TABLE hub_docs (
        hub TEXT NOT NULL,
        channel TEXT NOT NULL,
        key TEXT NOT NULL,
        value TEXT NOT NULL,
        fetched_at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (hub, channel, key)
    );",
    // 9: drafts kept on the hub too (`drafts.rs`): the web's scope, the hub's
    // mid and last edit (ms), unsent local text, the web composer's extras.
    "ALTER TABLE drafts ADD COLUMN mid TEXT NOT NULL DEFAULT '';
    ALTER TABLE drafts ADD COLUMN scope TEXT NOT NULL DEFAULT '';
    ALTER TABLE drafts ADD COLUMN extra TEXT NOT NULL DEFAULT '';
    ALTER TABLE drafts ADD COLUMN server_updated INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE drafts ADD COLUMN dirty INTEGER NOT NULL DEFAULT 0;",
    // 10: pulled drafts were dated by the pull, not the hub's last edit.
    "UPDATE drafts SET updated_at = datetime(server_updated / 1000, 'unixepoch')
     WHERE server_updated > 0 AND dirty = 0;",
    // 11: files to upload with an item (any kind), `[{path, bb?}]` JSON.
    "ALTER TABLE outbox ADD COLUMN files TEXT NOT NULL DEFAULT '';",
];

/// One `(hub, channel)` identity (ARCHITECTURE §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub hub: String,
    pub channel: String,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, Error> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self, Error> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self, Error> {
        // WAL lets the TUI read while the daemon writes (ARCHITECTURE §1).
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// SQLite's `integrity_check`: the problems found, none when intact.
    pub fn integrity(&self) -> Result<Vec<String>, Error> {
        let mut st = self.conn.prepare("PRAGMA integrity_check")?;
        let rows: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(rows.into_iter().filter(|r| r != "ok").collect())
    }

    pub fn add_account(&self, acct: &Account, display_name: &str) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO accounts (hub, channel, display_name) VALUES (?1, ?2, ?3)
             ON CONFLICT (hub, channel) DO UPDATE SET display_name = excluded.display_name",
            params![acct.hub, acct.channel, display_name],
        )?;
        Ok(())
    }

    pub fn accounts(&self) -> Result<Vec<Account>, Error> {
        let mut st = self
            .conn
            .prepare("SELECT hub, channel FROM accounts ORDER BY added_at, hub, channel")?;
        st.query_map([], |r| {
            Ok(Account {
                hub: r.get(0)?,
                channel: r.get(1)?,
            })
        })?
        .collect()
    }
}

impl Store {
    /// Stores a hub document (raw JSON) under `key`.
    pub fn put_doc(&self, acct: &Account, key: &str, value: &str) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO hub_docs (hub, channel, key, value) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (hub, channel, key) DO UPDATE SET
               value = excluded.value, fetched_at = datetime('now')",
            params![acct.hub, acct.channel, key, value],
        )?;
        Ok(())
    }

    /// Drops a stored hub document (its source changed; fetch it again).
    pub fn forget_doc(&self, acct: &Account, key: &str) -> Result<(), Error> {
        self.conn.execute(
            "DELETE FROM hub_docs WHERE hub = ?1 AND channel = ?2 AND key = ?3",
            params![acct.hub, acct.channel, key],
        )?;
        Ok(())
    }

    /// Drops every stored hub document whose key starts with `prefix`.
    pub fn forget_docs(&self, acct: &Account, prefix: &str) -> Result<(), Error> {
        self.conn.execute(
            "DELETE FROM hub_docs WHERE hub = ?1 AND channel = ?2 AND substr(key, 1, length(?3)) = ?3",
            params![acct.hub, acct.channel, prefix],
        )?;
        Ok(())
    }

    /// A stored hub document and its age in seconds.
    pub fn doc(&self, acct: &Account, key: &str) -> Result<Option<(String, i64)>, Error> {
        self.conn
            .query_row(
                "SELECT value, CAST(strftime('%s', 'now') - strftime('%s', fetched_at) AS INTEGER)
                 FROM hub_docs WHERE hub = ?1 AND channel = ?2 AND key = ?3",
                params![acct.hub, acct.channel, key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }
}

fn migrate(conn: &mut Connection) -> Result<(), Error> {
    let applied: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let applied = usize::try_from(applied).unwrap_or(usize::MAX);
    if applied > MIGRATIONS.len() {
        return Err(Error::InvalidParameterName(format!(
            "database schema version {applied} is newer than this build ({}); upgrade solidified-tui",
            MIGRATIONS.len()
        )));
    }
    let tx = conn.transaction()?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(applied) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
    }
    tx.commit()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn acct() -> Account {
        Account {
            hub: "https://hub.example".into(),
            channel: "alice".into(),
        }
    }

    #[test]
    fn migrations_are_idempotent_and_reject_newer_schemas() {
        let dir =
            std::env::temp_dir().join(format!("solidified-tui-store-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        Store::open(&path).unwrap();
        Store::open(&path).unwrap(); // second open applies nothing
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        assert!(Store::open(&path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn integrity_reports_damage() {
        let s = Store::open_in_memory().unwrap();
        assert!(s.integrity().unwrap().is_empty());
        // A row its own table forbids, as after a damaged write.
        s.conn
            .execute_batch(
                "CREATE TABLE t (a CHECK (a > 5));
                 PRAGMA ignore_check_constraints = ON;
                 INSERT INTO t VALUES (1);
                 PRAGMA ignore_check_constraints = OFF;",
            )
            .unwrap();
        assert!(!s.integrity().unwrap().is_empty());
    }

    #[test]
    fn upgrades_a_version_1_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(MIGRATIONS[0]).unwrap();
        tx.pragma_update(None, "user_version", 1).unwrap();
        tx.commit().unwrap();
        conn.execute(
            "INSERT INTO items VALUES ('h','c','u','m','','','t','t','t','','b','','a','x',0,0,'[]','{}',
             datetime('now'),'synced')",
            [],
        )
        .unwrap();
        let s = Store::init(conn).unwrap();
        let v: i64 = s
            .conn
            .query_row("SELECT viewer_liked FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 0);
    }

    #[test]
    fn docs_roundtrip_per_account() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.doc(&acct(), "nav").unwrap(), None);
        s.put_doc(&acct(), "nav", "{}").unwrap();
        s.put_doc(&acct(), "nav", "{\"a\":1}").unwrap();
        let (v, age) = s.doc(&acct(), "nav").unwrap().unwrap();
        assert_eq!((v.as_str(), age < 5), ("{\"a\":1}", true));
        let other = Account {
            channel: "bob".into(),
            ..acct()
        };
        assert_eq!(s.doc(&other, "nav").unwrap(), None);
    }

    #[test]
    fn accounts_upsert() {
        let s = Store::open_in_memory().unwrap();
        s.add_account(&acct(), "Alice").unwrap();
        s.add_account(&acct(), "Alice 2").unwrap();
        assert_eq!(s.accounts().unwrap(), vec![acct()]);
    }
}
