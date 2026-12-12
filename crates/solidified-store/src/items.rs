use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::{Account, Error, Store};

/// Feed order. All local: works offline, over everything cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    /// Threads with the newest post or reply first (the hub's "commented").
    #[default]
    Activity,
    /// Newest posts first, ignoring replies (the hub's "created").
    Newest,
    Replies,
    Likes,
}

impl Sort {
    pub const ALL: [Sort; 4] = [Sort::Activity, Sort::Newest, Sort::Replies, Sort::Likes];

    pub fn label(self) -> &'static str {
        match self {
            Sort::Activity => "latest activity",
            Sort::Newest => "newest posts",
            Sort::Replies => "most replies",
            Sort::Likes => "most liked",
        }
    }

    /// Config/CLI name.
    pub fn name(self) -> &'static str {
        match self {
            Sort::Activity => "activity",
            Sort::Newest => "newest",
            Sort::Replies => "replies",
            Sort::Likes => "likes",
        }
    }

    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

/// A cached post or comment.
#[derive(Debug, Clone, PartialEq, Default)]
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
    pub viewer_liked: bool,
    /// JSON array, e.g. `["thread_parent","private"]`.
    pub flags: String,
    pub raw_json: String,
    /// `synced`, or for optimistic rows `pending` / `failed` (SYNC-DESIGN A2).
    pub local_state: String,
}

const COLUMNS: &str = "uuid, mid, parent_mid, thr_parent, created, edited, commented, title, body,
    mimetype, author_name, author_addr, comment_count, like_count, viewer_liked, flags, raw_json,
    local_state";

fn from_row(r: &Row) -> rusqlite::Result<ItemRow> {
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
        viewer_liked: r.get(14)?,
        flags: r.get(15)?,
        raw_json: r.get(16)?,
        local_state: r.get(17)?,
    })
}

/// Inserts or replaces a server item (`local_state` becomes `synced`).
/// Returns whether it was new or changed (`edited`, `commented`, `comment_count`).
pub(crate) fn upsert(conn: &Connection, acct: &Account, it: &ItemRow) -> Result<bool, Error> {
    let prev: Option<(String, String, u32)> = conn
        .query_row(
            "SELECT edited, commented, comment_count FROM items
             WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
            params![acct.hub, acct.channel, it.uuid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let changed =
        prev.as_ref() != Some(&(it.edited.clone(), it.commented.clone(), it.comment_count));
    conn.execute(
        "INSERT INTO items (hub, channel, uuid, mid, parent_mid, thr_parent, created, edited,
            commented, title, body, mimetype, author_name, author_addr, comment_count,
            like_count, viewer_liked, flags, raw_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
         ON CONFLICT (hub, channel, uuid) DO UPDATE SET
            mid = excluded.mid, parent_mid = excluded.parent_mid,
            thr_parent = excluded.thr_parent, created = excluded.created,
            edited = excluded.edited, commented = excluded.commented,
            title = excluded.title, body = excluded.body, mimetype = excluded.mimetype,
            author_name = excluded.author_name, author_addr = excluded.author_addr,
            comment_count = excluded.comment_count, like_count = excluded.like_count,
            viewer_liked = excluded.viewer_liked, flags = excluded.flags,
            raw_json = excluded.raw_json, fetched_at = datetime('now'), local_state = 'synced'",
        params![
            acct.hub, acct.channel, it.uuid, it.mid, it.parent_mid, it.thr_parent, it.created,
            it.edited, it.commented, it.title, it.body, it.mimetype, it.author_name,
            it.author_addr, it.comment_count, it.like_count, it.viewer_liked, it.flags,
            it.raw_json
        ],
    )?;
    Ok(changed)
}

pub(crate) fn add_to_stream(
    conn: &Connection,
    acct: &Account,
    stream: &str,
    uuid: &str,
) -> Result<(), Error> {
    conn.execute(
        "INSERT OR IGNORE INTO streams (hub, channel, stream, uuid) VALUES (?1, ?2, ?3, ?4)",
        params![acct.hub, acct.channel, stream, uuid],
    )?;
    Ok(())
}

impl Store {
    /// Inserts or updates server items and adds them to `stream`, in one transaction.
    /// Returns how many were new or changed, which drives the pull stop rule
    /// (SYNC-DESIGN A1). A reaction still queued in the outbox keeps its local
    /// like (dislike, repeat, star) state, so a pull doesn't undo what the user just did.
    pub fn upsert_stream(
        &mut self,
        acct: &Account,
        stream: &str,
        items: &[ItemRow],
    ) -> Result<usize, Error> {
        let tx = self.conn.transaction()?;
        let mut changed = 0;
        for it in items {
            let pending_like: Option<bool> = tx
                .query_row(
                    "SELECT desired FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'react'
                       AND target = ?3 AND state != 'sent' ORDER BY id DESC LIMIT 1",
                    params![acct.hub, acct.channel, it.uuid],
                    |r| r.get(0),
                )
                .optional()?;
            let mut it = it.clone();
            if let Some(want) = pending_like
                && want != it.viewer_liked
            {
                it.viewer_liked = want;
                it.like_count = if want {
                    it.like_count + 1
                } else {
                    it.like_count.saturating_sub(1)
                };
            }
            changed += usize::from(upsert(&tx, acct, &it)?);
            let pending = |kind: &str| -> rusqlite::Result<Option<bool>> {
                tx.query_row(
                    "SELECT desired FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = ?4
                           AND target = ?3 AND state != 'sent' ORDER BY id DESC LIMIT 1",
                    params![acct.hub, acct.channel, it.uuid, kind],
                    |r| r.get(0),
                )
                .optional()
            };
            for verb in crate::Verb::ALL {
                if let Some(on) = pending(verb.as_str())? {
                    crate::outbox::set_reaction(&tx, acct, &it.uuid, verb, on)?;
                }
            }
            if let Some(on) = pending("star")? {
                crate::outbox::set_starred(&tx, acct, &it.uuid, on)?;
            }
            add_to_stream(&tx, acct, stream, &it.uuid)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Items of a stream, most recent activity first, including optimistic
    /// (pending/failed) rows.
    pub fn stream(
        &self,
        acct: &Account,
        stream: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ItemRow>, Error> {
        self.stream_sorted(acct, stream, Sort::Activity, limit, offset)
    }

    /// Items of a stream in the given order. Ties fall back to newest
    /// activity, so the order is stable between reloads.
    pub fn stream_sorted(
        &self,
        acct: &Account,
        stream: &str,
        sort: Sort,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ItemRow>, Error> {
        let order = match sort {
            Sort::Activity => "i.commented DESC, i.created DESC",
            Sort::Newest => "i.created DESC, i.commented DESC",
            Sort::Replies => "i.comment_count DESC, i.commented DESC",
            Sort::Likes => "i.like_count DESC, i.commented DESC",
        };
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM streams s JOIN items i USING (hub, channel, uuid)
             WHERE s.hub = ?1 AND s.channel = ?2 AND s.stream = ?3 AND i.local_state != 'deleted'
             ORDER BY {order}, i.uuid
             LIMIT ?4 OFFSET ?5"
        ))?;
        st.query_map(
            params![acct.hub, acct.channel, stream, limit, offset],
            from_row,
        )?
        .collect()
    }

    /// Like `upsert_stream`, returning the uuids that were new or changed
    /// (the pull uses them to fetch the changed threads' comments).
    pub fn upsert_stream_changed(
        &mut self,
        acct: &Account,
        stream: &str,
        items: &[ItemRow],
    ) -> Result<Vec<String>, Error> {
        let mut changed = Vec::new();
        for it in items {
            if self.upsert_stream(acct, stream, std::slice::from_ref(it))? > 0 {
                changed.push(it.uuid.clone());
            }
        }
        Ok(changed)
    }

    /// Drops from `stream` the synced items the hub no longer lists there: a
    /// fresh first page (`listed`, by last activity) is complete for activity
    /// after its oldest entry, so anything newer that it lacks was deleted or
    /// left the stream (a thread no longer a DM, say). `newer_than` None: the
    /// page was the whole stream. Ties with the boundary and queued (local)
    /// items stay. The items themselves stay cached. Returns how many left.
    pub fn prune_stream(
        &mut self,
        acct: &Account,
        stream: &str,
        listed: &[String],
        newer_than: Option<&str>,
    ) -> Result<usize, Error> {
        let tx = self.conn.transaction()?;
        let gone: Vec<String> = {
            let mut st = tx.prepare(
                "SELECT s.uuid FROM streams s JOIN items i
                   ON i.hub = s.hub AND i.channel = s.channel AND i.uuid = s.uuid
                 WHERE s.hub = ?1 AND s.channel = ?2 AND s.stream = ?3
                   AND i.local_state = 'synced' AND (?4 IS NULL OR i.commented > ?4)",
            )?;
            st.query_map(params![acct.hub, acct.channel, stream, newer_than], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|u| !listed.contains(u))
            .collect()
        };
        for u in &gone {
            tx.execute(
                "DELETE FROM streams WHERE hub = ?1 AND channel = ?2 AND stream = ?3 AND uuid = ?4",
                params![acct.hub, acct.channel, stream, u],
            )?;
        }
        tx.commit()?;
        Ok(gone.len())
    }

    /// The comments of a thread, oldest first: items whose `parent_mid` is the
    /// thread top, the top itself excluded. Queued replies included.
    pub fn thread(&self, acct: &Account, root_mid: &str) -> Result<Vec<ItemRow>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM items
             WHERE hub = ?1 AND channel = ?2 AND parent_mid = ?3 AND mid != ?3
               AND local_state != 'deleted'
             ORDER BY created, uuid"
        ))?;
        st.query_map(params![acct.hub, acct.channel, root_mid], from_row)?
            .collect()
    }

    /// Stores a thread's complete comment list (a full `/comments` fetch).
    /// Synced comments missing from it were deleted on the hub and are hidden;
    /// queued (local) replies are left alone. Returns how many were new or changed.
    pub fn replace_thread(
        &mut self,
        acct: &Account,
        root_mid: &str,
        comments: &[ItemRow],
    ) -> Result<usize, Error> {
        let tx = self.conn.transaction()?;
        let mut changed = 0;
        for c in comments {
            changed += usize::from(upsert(&tx, acct, c)?);
        }
        let keep: Vec<&str> = comments.iter().map(|c| c.uuid.as_str()).collect();
        let mut st = tx.prepare(
            "SELECT uuid FROM items WHERE hub = ?1 AND channel = ?2 AND parent_mid = ?3
               AND mid != ?3 AND local_state = 'synced'",
        )?;
        let gone: Vec<String> = st
            .query_map(params![acct.hub, acct.channel, root_mid], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?
            .into_iter()
            .filter(|u| !keep.contains(&u.as_str()))
            .collect();
        drop(st);
        for u in &gone {
            tx.execute(
                "UPDATE items SET local_state = 'deleted' WHERE hub = ?1 AND channel = ?2 AND uuid = ?3",
                params![acct.hub, acct.channel, u],
            )?;
        }
        tx.commit()?;
        Ok(changed + gone.len())
    }

    pub fn item(&self, acct: &Account, uuid: &str) -> Result<Option<ItemRow>, Error> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM items WHERE hub = ?1 AND channel = ?2 AND uuid = ?3"
                ),
                params![acct.hub, acct.channel, uuid],
                from_row,
            )
            .optional()
    }

    /// The cached item with this `mid` (a comment's thread top, via `parent_mid`).
    pub fn item_by_mid(&self, acct: &Account, mid: &str) -> Result<Option<ItemRow>, Error> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM items WHERE hub = ?1 AND channel = ?2 AND mid = ?3"
                ),
                params![acct.hub, acct.channel, mid],
                from_row,
            )
            .optional()
    }

    /// Cached posts and comments matching every word of `query` (prefix match,
    /// in title, body or author name), best match first.
    pub fn search(&self, acct: &Account, query: &str, limit: u32) -> Result<Vec<ItemRow>, Error> {
        let Some(m) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM items
             JOIN (SELECT hub, channel, uuid, rank FROM items_fts WHERE items_fts MATCH ?3) f
               USING (hub, channel, uuid)
             WHERE hub = ?1 AND channel = ?2 AND local_state != 'deleted'
             ORDER BY f.rank LIMIT ?4"
        ))?;
        st.query_map(params![acct.hub, acct.channel, m, limit], from_row)?
            .collect()
    }
}

/// User words → an FTS5 query: each word a quoted prefix term (so `"`, `-`,
/// `:` or `AND` typed by the user are text, never syntax), all required.
fn fts_query(q: &str) -> Option<String> {
    let terms: Vec<String> = q
        .split_whitespace()
        .map(|w| format!("\"{}\"*", w.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tests::acct;

    pub fn item(uuid: &str, commented: &str, comments: u32) -> ItemRow {
        ItemRow {
            uuid: uuid.into(),
            mid: format!("https://hub.example/item/{uuid}"),
            created: "2026-01-01 00:00:00".into(),
            edited: "2026-01-01 00:00:00".into(),
            commented: commented.into(),
            body: format!("body {uuid}"),
            mimetype: "text/bbcode".into(),
            author_name: "Alice".into(),
            author_addr: "alice@hub.example".into(),
            comment_count: comments,
            flags: "[]".into(),
            raw_json: "{}".into(),
            local_state: "synced".into(),
            ..Default::default()
        }
    }

    #[test]
    fn prune_drops_only_unlisted_synced_items_inside_the_window() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        let local = item("q", "2026-01-09 00:00:00", 0);
        s.upsert_stream(
            &a,
            "direct",
            &[
                item("new", "2026-01-08 00:00:00", 0),
                item("gone", "2026-01-07 00:00:00", 0),
                item("edge", "2026-01-05 00:00:00", 0),
                item("old", "2026-01-01 00:00:00", 0),
                local,
            ],
        )
        .unwrap();
        // A queued post, as the outbox marks it.
        s.conn
            .execute(
                "UPDATE items SET local_state = 'pending' WHERE uuid = 'q'",
                [],
            )
            .unwrap();
        // The hub's first page: "new" and one entry at 01-05; "gone" is missing.
        let listed = vec!["new".to_owned(), "other".to_owned()];
        let n = s
            .prune_stream(&a, "direct", &listed, Some("2026-01-05 00:00:00"))
            .unwrap();
        assert_eq!(n, 1);
        let left: Vec<String> = s
            .stream(&a, "direct", 10, 0)
            .unwrap()
            .into_iter()
            .map(|i| i.uuid)
            .collect();
        assert!(left.contains(&"edge".to_owned()) && left.contains(&"old".to_owned()));
        assert!(left.contains(&"q".to_owned()) && !left.contains(&"gone".to_owned()));
        // Still cached, just not in that stream.
        assert!(s.item(&a, "gone").unwrap().is_some());
        // The whole stream on one page: everything unlisted goes.
        assert_eq!(s.prune_stream(&a, "direct", &listed, None).unwrap(), 2);
    }

    fn comment(uuid: &str, root: &str, thr: &str, created: &str) -> ItemRow {
        ItemRow {
            mid: format!("https://hub.example/item/{uuid}"),
            parent_mid: format!("https://hub.example/item/{root}"),
            thr_parent: format!("https://hub.example/item/{thr}"),
            created: created.into(),
            ..item(uuid, created, 0)
        }
    }

    #[test]
    fn threads_replace_and_hide_deleted_comments() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        let root = ItemRow {
            parent_mid: "https://hub.example/item/p".into(),
            ..item("p", "2026-01-01 00:00:00", 2)
        };
        s.upsert_stream(&a, "network", &[root]).unwrap();
        let root_mid = "https://hub.example/item/p";
        let c1 = comment("c1", "p", "p", "2026-01-01 01:00:00");
        let c2 = comment("c2", "p", "c1", "2026-01-01 02:00:00");
        assert_eq!(
            s.replace_thread(&a, root_mid, &[c1.clone(), c2.clone()])
                .unwrap(),
            2
        );
        let t: Vec<_> = s
            .thread(&a, root_mid)
            .unwrap()
            .into_iter()
            .map(|c| c.uuid)
            .collect();
        assert_eq!(t, ["c1", "c2"], "root excluded, oldest first");
        // c2 deleted on the hub: hidden after the next full fetch.
        assert_eq!(s.replace_thread(&a, root_mid, &[c1]).unwrap(), 1);
        let t: Vec<_> = s
            .thread(&a, root_mid)
            .unwrap()
            .into_iter()
            .map(|c| c.uuid)
            .collect();
        assert_eq!(t, ["c1"]);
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

        // Other orders over the same rows.
        fn ids(s: &Store, a: &Account, sort: Sort) -> Vec<String> {
            s.stream_sorted(a, "network", sort, 10, 0)
                .unwrap()
                .into_iter()
                .map(|r| r.uuid)
                .collect()
        }
        assert_eq!(ids(&s, &a, Sort::Replies), ["a", "b"], "a has 1 reply");
        let mut liked = item("c", "2026-01-01 08:00:00", 0);
        liked.like_count = 9;
        liked.created = "2026-01-03 00:00:00".into();
        s.upsert_stream(&a, "network", &[liked]).unwrap();
        assert_eq!(ids(&s, &a, Sort::Likes)[0], "c");
        assert_eq!(
            ids(&s, &a, Sort::Newest)[0],
            "c",
            "newest post, though least recent activity"
        );
        assert_eq!(ids(&s, &a, Sort::Activity), ["a", "b", "c"]);
        assert_eq!(Sort::Likes.next(), Sort::Activity);

        let other = Account {
            channel: "bob".into(),
            ..a.clone()
        };
        assert!(s.stream(&other, "network", 10, 0).unwrap().is_empty());
        assert!(s.stream(&a, "hq", 10, 0).unwrap().is_empty());
    }

    #[test]
    fn search_finds_words_follows_edits_and_deletes() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        let mut p = item("p", "2026-01-01 00:00:00", 0);
        p.body = "Grüße from the [b]Café[/b] meetup".into();
        s.upsert_stream(&a, "network", &[p.clone()]).unwrap();
        let mut c = comment("c", "p", "p", "2026-01-01 01:00:00");
        c.author_name = "Bob Builder".into();
        s.replace_thread(&a, &p.mid, &[c]).unwrap();

        let ids = |s: &Store, q: &str| -> Vec<String> {
            s.search(&a, q, 10)
                .unwrap()
                .into_iter()
                .map(|r| r.uuid)
                .collect()
        };
        assert_eq!(
            ids(&s, "cafe meet"),
            ["p"],
            "diacritics folded, prefix, AND"
        );
        assert_eq!(ids(&s, "grusse"), Vec::<String>::new(), "ß is not ss");
        assert_eq!(ids(&s, "bob"), ["c"], "comments and author names");
        assert!(
            ids(&s, "\" AND -: (").is_empty(),
            "syntax is text, not an error"
        );
        assert!(ids(&s, "   ").is_empty());
        assert_eq!(s.item_by_mid(&a, &p.mid).unwrap().unwrap().uuid, "p");

        // Edited on the hub: the index follows.
        p.body = "moved to the library".into();
        p.edited = "2026-01-02 00:00:00".into();
        s.upsert_stream(&a, "network", &[p]).unwrap();
        assert!(ids(&s, "cafe").is_empty());
        assert_eq!(ids(&s, "libr"), ["p"]);
        // Deleted on the hub: hidden.
        s.replace_thread(&a, "https://hub.example/item/p", &[])
            .unwrap();
        assert!(ids(&s, "bob").is_empty());
        // Other channels don't leak in.
        let other = Account {
            channel: "bob".into(),
            ..a.clone()
        };
        assert!(s.search(&other, "libr", 10).unwrap().is_empty());
    }
}
