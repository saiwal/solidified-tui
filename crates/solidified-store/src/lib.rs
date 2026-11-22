//! SQLite schema, migrations, outbox, cursors and FTS5 search.
//!
//! Knows nothing about the HTTP API: callers map API models to the row types here.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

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
];

/// One `(hub, channel)` identity (ARCHITECTURE §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub hub: String,
    pub channel: String,
}

/// A cached post or comment.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemRow {
    pub uuid: String,
    pub mid: String,
    pub parent_mid: String,
    pub thr_parent: String,
    /// UTC, `YYYY-MM-DD HH:MM:SS` as the hub sends it.
    pub created: String,
    pub edited: String,
    pub commented: String,
    pub title: String,
    pub body: String,
    pub mimetype: String,
    pub author_name: String,
    pub author_addr: String,
    pub comment_count: u32,
    pub like_count: u32,
    /// JSON array, e.g. `["thread_parent","private"]`.
    pub flags: String,
    pub raw_json: String,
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

    /// Inserts or updates items and adds them to `stream`, in one transaction.
    /// Returns how many were new or changed (`edited`, `commented` or
    /// `comment_count` differ), which drives the pull stop rule (SYNC-DESIGN A1).
    pub fn upsert_stream(
        &mut self,
        acct: &Account,
        stream: &str,
        items: &[ItemRow],
    ) -> Result<usize, Error> {
        let tx = self.conn.transaction()?;
        let mut changed = 0;
        for it in items {
            let prev: Option<(String, String, u32)> = tx
                .query_row(
                    "SELECT edited, commented, comment_count FROM items
                     WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
                    params![acct.hub, acct.channel, it.uuid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if prev.as_ref() != Some(&(it.edited.clone(), it.commented.clone(), it.comment_count)) {
                changed += 1;
            }
            tx.execute(
                "INSERT INTO items (hub, channel, uuid, mid, parent_mid, thr_parent, created, edited,
                    commented, title, body, mimetype, author_name, author_addr, comment_count,
                    like_count, flags, raw_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                 ON CONFLICT (hub, channel, uuid) DO UPDATE SET
                    mid = excluded.mid, parent_mid = excluded.parent_mid,
                    thr_parent = excluded.thr_parent, created = excluded.created,
                    edited = excluded.edited, commented = excluded.commented,
                    title = excluded.title, body = excluded.body, mimetype = excluded.mimetype,
                    author_name = excluded.author_name, author_addr = excluded.author_addr,
                    comment_count = excluded.comment_count, like_count = excluded.like_count,
                    flags = excluded.flags, raw_json = excluded.raw_json,
                    fetched_at = datetime('now'), local_state = 'synced'",
                params![
                    acct.hub, acct.channel, it.uuid, it.mid, it.parent_mid, it.thr_parent,
                    it.created, it.edited, it.commented, it.title, it.body, it.mimetype,
                    it.author_name, it.author_addr, it.comment_count, it.like_count, it.flags,
                    it.raw_json
                ],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO streams (hub, channel, stream, uuid) VALUES (?1, ?2, ?3, ?4)",
                params![acct.hub, acct.channel, stream, it.uuid],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Items of a stream, most recent activity first.
    pub fn stream(
        &self,
        acct: &Account,
        stream: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ItemRow>, Error> {
        let mut st = self.conn.prepare(
            "SELECT i.uuid, i.mid, i.parent_mid, i.thr_parent, i.created, i.edited, i.commented,
                    i.title, i.body, i.mimetype, i.author_name, i.author_addr, i.comment_count,
                    i.like_count, i.flags, i.raw_json
             FROM streams s JOIN items i USING (hub, channel, uuid)
             WHERE s.hub = ?1 AND s.channel = ?2 AND s.stream = ?3 AND i.local_state != 'deleted'
             ORDER BY i.commented DESC, i.created DESC
             LIMIT ?4 OFFSET ?5",
        )?;
        st.query_map(
            params![acct.hub, acct.channel, stream, limit, offset],
            |r| {
                Ok(ItemRow {
                    uuid: r.get(0)?,
                    mid: r.get(1)?,
                    parent_mid: r.get(2)?,
                    thr_parent: r.get(3)?,
                    created: r.get(4)?,
                    edited: r.get(5)?,
                    commented: r.get(6)?,
                    title: r.get(7)?,
                    body: r.get(8)?,
                    mimetype: r.get(9)?,
                    author_name: r.get(10)?,
                    author_addr: r.get(11)?,
                    comment_count: r.get(12)?,
                    like_count: r.get(13)?,
                    flags: r.get(14)?,
                    raw_json: r.get(15)?,
                })
            },
        )?
        .collect()
    }
}

fn migrate(conn: &mut Connection) -> Result<(), Error> {
    let applied: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let applied = usize::try_from(applied).unwrap_or(usize::MAX);
    if applied > MIGRATIONS.len() {
        return Err(Error::InvalidParameterName(format!(
            "database schema version {applied} is newer than this build ({}); upgrade utsukta",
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
mod tests {
    use super::*;

    fn acct() -> Account {
        Account {
            hub: "https://hub.example".into(),
            channel: "alice".into(),
        }
    }

    fn item(uuid: &str, commented: &str, comments: u32) -> ItemRow {
        ItemRow {
            uuid: uuid.into(),
            mid: format!("https://hub.example/item/{uuid}"),
            parent_mid: String::new(),
            thr_parent: String::new(),
            created: "2026-01-01 00:00:00".into(),
            edited: "2026-01-01 00:00:00".into(),
            commented: commented.into(),
            title: String::new(),
            body: format!("body {uuid}"),
            mimetype: "text/bbcode".into(),
            author_name: "Alice".into(),
            author_addr: "alice@hub.example".into(),
            comment_count: comments,
            like_count: 0,
            flags: "[]".into(),
            raw_json: "{}".into(),
        }
    }

    #[test]
    fn migrations_are_idempotent_and_reject_newer_schemas() {
        let dir = std::env::temp_dir().join(format!("utsukta-store-test-{}", std::process::id()));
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
    fn accounts_upsert() {
        let s = Store::open_in_memory().unwrap();
        s.add_account(&acct(), "Alice").unwrap();
        s.add_account(&acct(), "Alice 2").unwrap();
        assert_eq!(s.accounts().unwrap(), vec![acct()]);
    }

    #[test]
    fn upsert_counts_changes_and_orders_by_activity() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        let page = [
            item("a", "2026-01-01 10:00:00", 0),
            item("b", "2026-01-01 12:00:00", 0),
        ];
        assert_eq!(s.upsert_stream(&a, "network", &page).unwrap(), 2);
        assert_eq!(s.upsert_stream(&a, "network", &page).unwrap(), 0);

        let newer = [item("a", "2026-01-02 09:00:00", 1)];
        assert_eq!(s.upsert_stream(&a, "network", &newer).unwrap(), 1);
        let rows = s.stream(&a, "network", 10, 0).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.uuid.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(rows[0].comment_count, 1);

        let other = Account {
            channel: "bob".into(),
            ..a.clone()
        };
        assert!(s.stream(&other, "network", 10, 0).unwrap().is_empty());
        assert!(s.stream(&a, "hq", 10, 0).unwrap().is_empty());
    }
}
