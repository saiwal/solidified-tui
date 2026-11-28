//! Drafts, kept here and on the hub (`/spa/drafts`, the web's drafts).
//!
//! A row is keyed by `target`: a composer slot (`""` new post, `note:<uuid>`,
//! `articles:<uuid>`, `wiki:<wiki>/<page>`, `dm:<xids>`, a reply's parent
//! uuid) or `draft:<id>` for a hub draft no slot holds right now (the web
//! keeps any number of drafts of one kind; opening one moves it into its
//! slot, `resume_draft`). `<target>#title` rows hold titles.
//!
//! Synced rows carry the web's `scope` (`post:new`, `article:edit:<uuid>`,
//! …), the hub's `mid` once created, the hub's `updated` (ms) last seen, and
//! `dirty` while local text hasn't reached the hub. Edits queue outbox kind
//! `draft_save` (coalesced per target; flush reads the row then), deletes
//! `draft_delete` (by mid). Replies stay local, as on the web.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::outbox::{OutboxKind, insert, new_key, replace_or_insert, sent};
use crate::{Account, Error, Store};

/// The scope types the TUI syncs (`GET /spa/drafts?type=`).
pub const DRAFT_TYPES: &str = "post,article,card,webpage,wiki,note,dm";
const TITLE: &str = "#title";
/// Prefix of a hub draft not held by a composer slot.
const LOOSE: &str = "draft:";

/// What a draft is for, in the web's words; `None`: local only (replies,
/// titles, loose rows, whose scope is their column).
pub fn scope_of(target: &str, hub: &str) -> Option<String> {
    if target.ends_with(TITLE) || target.starts_with(LOOSE) {
        return None;
    }
    if target.is_empty() {
        return Some("post:new".into());
    }
    if target.starts_with("dm:") {
        return Some("dm:new".into());
    }
    if let Some(u) = target.strip_prefix("note:") {
        // The web keys note edits by mid, which is the hub's /item/<uuid>.
        return Some(if u.is_empty() {
            "note:new".into()
        } else {
            format!("note:edit:{hub}/item/{u}")
        });
    }
    if let Some(wp) = target.strip_prefix("wiki:") {
        let (w, p) = wp.split_once('/')?;
        return Some(format!("wiki:{w}:{p}"));
    }
    for (plural, kind) in [
        ("articles:", "article"),
        ("cards:", "card"),
        ("webpages:", "webpage"),
    ] {
        if let Some(u) = target.strip_prefix(plural) {
            return Some(if u.is_empty() {
                format!("{kind}:new")
            } else {
                format!("{kind}:edit:{u}")
            });
        }
    }
    None
}

/// The composer slot a scope opens in; `dm` needs the recipients (`dm_to`,
/// their xids as a JSON array). `None`: not something the TUI writes.
pub fn slot_of(scope: &str, dm_to: &str) -> Option<String> {
    let (kind, rest) = scope.split_once(':')?;
    let (action, id) = rest.split_once(':').unwrap_or((rest, ""));
    match (kind, action) {
        ("post", "new") => Some(String::new()),
        ("dm", "new") => Some(format!("dm:{dm_to}")),
        ("note", "new") => Some("note:".into()),
        ("note", "edit") => Some(format!("note:{}", id.rsplit('/').next()?)),
        ("article" | "card" | "webpage", "new" | "edit") => {
            let plural = format!("{kind}s");
            Some(format!(
                "{plural}:{}",
                if action == "new" { "" } else { id }
            ))
        }
        ("wiki", w) if !id.is_empty() && !id.contains(':') => Some(format!("wiki:{w}/{id}")),
        _ => None,
    }
}

/// The xids of a web DM draft's `extra.to`, as a JSON array.
fn dm_to(c: &Connection, extra: &str) -> Result<String, Error> {
    c.query_row(
        "SELECT COALESCE(json_group_array(json_extract(value, '$.xid')), '[]')
         FROM json_each(CASE WHEN json_valid(?1) THEN ?1 ELSE '{}' END, '$.to')",
        params![extra],
        |r| r.get(0),
    )
}

/// What flush sends for a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftPush {
    pub scope: String,
    pub mid: String,
    pub title: String,
    pub body: String,
    /// The hub's `extra` as last seen (JSON, "" = none).
    pub extra: String,
}

/// A draft as the hub lists it (`ServerDraft`, mapped by solidified-sync).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftRow {
    pub mid: String,
    pub scope: String,
    pub updated: i64,
    pub title: String,
    pub body: String,
    pub extra: String,
}

/// A loose row's target for a hub draft (its uuid, the end of its mid).
fn loose(mid: &str) -> String {
    format!("{LOOSE}{}", mid.rsplit('/').next().unwrap_or(mid))
}

fn set_title(tx: &Connection, acct: &Account, target: &str, title: &str) -> Result<(), Error> {
    let t = format!("{target}{TITLE}");
    if title.trim().is_empty() {
        tx.execute(
            "DELETE FROM drafts WHERE hub = ?1 AND channel = ?2 AND target = ?3",
            params![acct.hub, acct.channel, t],
        )?;
    } else {
        tx.execute(
            "INSERT INTO drafts (hub, channel, target, body) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (hub, channel, target) DO UPDATE SET body = excluded.body",
            params![acct.hub, acct.channel, t, title],
        )?;
    }
    Ok(())
}

fn rename(tx: &Connection, acct: &Account, from: &str, to: &str) -> Result<(), Error> {
    for (a, b) in [
        (from.to_owned(), to.to_owned()),
        (format!("{from}{TITLE}"), format!("{to}{TITLE}")),
    ] {
        tx.execute(
            "UPDATE drafts SET target = ?4 WHERE hub = ?1 AND channel = ?2 AND target = ?3",
            params![acct.hub, acct.channel, a, b],
        )?;
    }
    tx.execute(
        "UPDATE outbox SET target = ?4 WHERE hub = ?1 AND channel = ?2 AND kind = 'draft_save'
           AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed', 'unknown')",
        params![acct.hub, acct.channel, from, to],
    )?;
    Ok(())
}

/// Marks a synced draft changed and queues its push (one per target).
pub(crate) fn touch(tx: &Transaction, acct: &Account, target: &str) -> Result<(), Error> {
    let scope: Option<String> = tx
        .query_row(
            "SELECT scope FROM drafts WHERE hub = ?1 AND channel = ?2 AND target = ?3",
            params![acct.hub, acct.channel, target],
            |r| r.get(0),
        )
        .optional()?;
    let scope = match scope {
        Some(s) if !s.is_empty() => s,
        Some(_) => match scope_of(target, &acct.hub) {
            Some(s) => s,
            None => return Ok(()),
        },
        None => return Ok(()),
    };
    tx.execute(
        "UPDATE drafts SET scope = ?4, dirty = 1 WHERE hub = ?1 AND channel = ?2 AND target = ?3",
        params![acct.hub, acct.channel, target, scope],
    )?;
    replace_or_insert(tx, acct, OutboxKind::DraftSave, target, "", None)?;
    Ok(())
}

/// Drops a draft row (and its title); a hub copy gets a queued delete.
fn drop_row(tx: &Transaction, acct: &Account, target: &str) -> Result<(), Error> {
    let mid: Option<String> = tx
        .query_row(
            "SELECT mid FROM drafts WHERE hub = ?1 AND channel = ?2 AND target = ?3",
            params![acct.hub, acct.channel, target],
            |r| r.get(0),
        )
        .optional()?;
    tx.execute(
        "DELETE FROM drafts WHERE hub = ?1 AND channel = ?2 AND target IN (?3, ?3 || '#title')",
        params![acct.hub, acct.channel, target],
    )?;
    // A push still waiting is moot; one already sending cleans up after itself (flush).
    tx.execute(
        "DELETE FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'draft_save'
           AND target = ?3 AND state IN ('pending', 'retry_wait', 'failed')",
        params![acct.hub, acct.channel, target],
    )?;
    if let Some(mid) = mid.filter(|m| !m.is_empty()) {
        insert(
            tx,
            acct,
            &new_key(),
            OutboxKind::DraftDelete,
            &mid,
            "",
            "",
            None,
            None,
            "",
        )?;
    }
    Ok(())
}

impl Store {
    /// The saved draft for a composer slot (or a `#title` row).
    pub fn draft(&self, acct: &Account, target: &str) -> Result<Option<String>, Error> {
        self.conn
            .query_row(
                "SELECT body FROM drafts WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                params![acct.hub, acct.channel, target],
                |r| r.get(0),
            )
            .optional()
    }

    /// All drafts, newest first: (target, body, scope). Target "" is a new
    /// post, `draft:…` a hub draft no composer holds, a bare uuid a reply.
    pub fn drafts(&self, acct: &Account) -> Result<Vec<(String, String, String)>, Error> {
        let mut st = self.conn.prepare(
            "SELECT target, body, scope FROM drafts WHERE hub = ?1 AND channel = ?2
             AND target NOT LIKE '%#title' ORDER BY updated_at DESC, target",
        )?;
        st.query_map(params![acct.hub, acct.channel], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect()
    }

    /// Saves (or, with blank text, deletes) what the user typed; synced kinds
    /// queue a push (or a delete of the hub copy). Unchanged text is a no-op.
    pub fn save_draft(&self, acct: &Account, target: &str, body: &str) -> Result<(), Error> {
        let tx = self.conn.unchecked_transaction()?;
        let old = self.draft(acct, target)?;
        if old.as_deref() == Some(body) || (old.is_none() && body.trim().is_empty()) {
            return Ok(());
        }
        if let Some(base) = target.strip_suffix(TITLE) {
            set_title(&tx, acct, base, body)?;
            touch(&tx, acct, base)?;
        } else if body.trim().is_empty() {
            drop_row(&tx, acct, target)?;
        } else {
            tx.execute(
                "INSERT INTO drafts (hub, channel, target, body) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (hub, channel, target)
                 DO UPDATE SET body = excluded.body, updated_at = datetime('now')",
                params![acct.hub, acct.channel, target, body],
            )?;
            touch(&tx, acct, target)?;
        }
        tx.commit()
    }

    /// A draft's `extra` (JSON in the web's draft shape, e.g. a post's
    /// audience and poll as `PostComposer` keeps them; "" = none).
    pub fn draft_extra(&self, acct: &Account, target: &str) -> Result<String, Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT extra FROM drafts WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                params![acct.hub, acct.channel, target],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default())
    }

    /// Sets the `extra` of a draft row without making it a change (an
    /// edit's starting options, like `seed_draft`'s text).
    pub fn seed_draft_extra(&self, acct: &Account, target: &str, extra: &str) -> Result<(), Error> {
        self.conn.execute(
            "UPDATE drafts SET extra = ?4 WHERE hub = ?1 AND channel = ?2 AND target = ?3",
            params![acct.hub, acct.channel, target, extra],
        )?;
        Ok(())
    }

    /// Sets a draft's `extra` and queues its push when it changed. Only for
    /// a draft that exists (has text): options alone aren't a draft.
    pub fn set_draft_extra(&self, acct: &Account, target: &str, extra: &str) -> Result<(), Error> {
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE drafts SET extra = ?4, updated_at = datetime('now')
             WHERE hub = ?1 AND channel = ?2 AND target = ?3 AND extra IS NOT ?4",
            params![acct.hub, acct.channel, target, extra],
        )?;
        if n > 0 {
            touch(&tx, acct, target)?;
        }
        tx.commit()
    }

    /// Fills a composer slot with an item's current text, for editing it:
    /// not a draft yet (the hub hears of it once it is changed).
    pub fn seed_draft(&self, acct: &Account, target: &str, body: &str) -> Result<(), Error> {
        // server_updated -1: not a draft, so `merge_drafts` won't push it.
        self.conn.execute(
            "INSERT INTO drafts (hub, channel, target, body, server_updated)
             VALUES (?1, ?2, ?3, ?4, -1)
             ON CONFLICT (hub, channel, target) DO UPDATE SET body = excluded.body",
            params![acct.hub, acct.channel, target, body],
        )?;
        Ok(())
    }

    /// What to send for a queued `draft_save`; `None`: nothing (gone, or not synced).
    pub fn draft_push(&self, acct: &Account, target: &str) -> Result<Option<DraftPush>, Error> {
        let Some((scope, mid, body, extra)) = self
            .conn
            .query_row(
                "SELECT scope, mid, body, extra FROM drafts
                 WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                params![acct.hub, acct.channel, target],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let scope: String = scope;
        let body: String = body;
        if scope.is_empty() || body.trim().is_empty() {
            return Ok(None);
        }
        let title = self
            .draft(acct, &format!("{target}{TITLE}"))?
            .unwrap_or_default();
        Ok(Some(DraftPush {
            scope,
            mid,
            title,
            body,
            extra,
        }))
    }

    /// A `draft_save` reached the hub as `mid` with `body`. The row is clean
    /// unless it changed meanwhile. When the row is gone (sent as a post
    /// meanwhile) the outbox row turns into a `draft_delete` of that copy,
    /// still ahead of the post: core's duplicate check would otherwise
    /// swallow the post, which has the same text. Returns false then.
    pub fn draft_pushed(
        &mut self,
        acct: &Account,
        id: i64,
        target: &str,
        mid: &str,
        body: &str,
    ) -> Result<bool, Error> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE drafts SET mid = ?4, dirty = CASE WHEN body = ?5 THEN 0 ELSE dirty END
             WHERE hub = ?1 AND channel = ?2 AND target = ?3",
            params![acct.hub, acct.channel, target, mid, body],
        )?;
        if n == 1 {
            sent(&tx, id, mid)?;
        } else {
            tx.execute(
                "UPDATE outbox SET kind = 'draft_delete', target = ?2, state = 'pending',
                    attempts = 0, next_attempt_at = 0, last_error = '' WHERE id = ?1",
                params![id, mid],
            )?;
        }
        tx.commit()?;
        Ok(n == 1)
    }

    /// Reconciles with the hub's list (all of `DRAFT_TYPES`). Hub edits
    /// replace clean rows; both sides changed keeps both (the local text is
    /// pushed as a new draft); a draft gone from the hub goes here unless it
    /// has unsent text. Then queues pushes for changed rows that lack one
    /// (drafts from before syncing, a mid the hub dropped). Returns how many
    /// rows changed.
    pub fn merge_drafts(&mut self, acct: &Account, hub: &[DraftRow]) -> Result<usize, Error> {
        let tx = self.conn.transaction()?;
        let mut changed = 0;
        let local: Vec<(String, String, i64, bool, String)> = tx
            .prepare(
                "SELECT target, mid, server_updated, dirty, body FROM drafts
                 WHERE hub = ?1 AND channel = ?2 AND mid != ''",
            )?
            .query_map(params![acct.hub, acct.channel], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<Result<_, _>>()?;
        let put = |tx: &Transaction, target: &str, d: &DraftRow| -> Result<(), Error> {
            tx.execute(
                // Dated by the hub's last edit, so the list sorts like the web's.
                "INSERT INTO drafts (hub, channel, target, body, mid, scope, extra, server_updated, dirty, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, datetime(?8 / 1000, 'unixepoch'))
                 ON CONFLICT (hub, channel, target) DO UPDATE SET body = excluded.body,
                    mid = excluded.mid, scope = excluded.scope, extra = excluded.extra,
                    server_updated = excluded.server_updated, dirty = 0,
                    updated_at = excluded.updated_at",
                params![
                    acct.hub, acct.channel, target, d.body, d.mid, d.scope, d.extra, d.updated
                ],
            )?;
            set_title(tx, acct, target, &d.title)
        };
        for d in hub {
            match local.iter().find(|l| l.1 == d.mid) {
                Some(l) if l.2 == d.updated => {}
                Some(l) if !l.3 => {
                    put(&tx, &l.0, d)?;
                    changed += 1;
                }
                Some(l) if l.4 == d.body => {
                    tx.execute(
                        "UPDATE drafts SET server_updated = ?4
                         WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                        params![acct.hub, acct.channel, l.0, d.updated],
                    )?;
                }
                Some(l) => {
                    // Edited on both sides: keep both. Ours becomes a new hub draft.
                    tx.execute(
                        "UPDATE drafts SET mid = '', server_updated = 0
                         WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                        params![acct.hub, acct.channel, l.0],
                    )?;
                    put(&tx, &loose(&d.mid), d)?;
                    changed += 1;
                }
                None => {
                    if slot_of(&d.scope, &dm_to(&tx, &d.extra)?).is_some() {
                        put(&tx, &loose(&d.mid), d)?;
                        changed += 1;
                    }
                }
            }
        }
        for (target, mid, _, dirty, _) in &local {
            if hub.iter().any(|d| &d.mid == mid) {
                continue;
            }
            if *dirty {
                tx.execute(
                    "UPDATE drafts SET mid = '', server_updated = 0
                     WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                    params![acct.hub, acct.channel, target],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM drafts WHERE hub = ?1 AND channel = ?2 AND target IN (?3, ?3 || '#title')",
                    params![acct.hub, acct.channel, target],
                )?;
                changed += 1;
            }
        }
        // Drafts typed before syncing existed, or whose push got lost.
        let unsynced: Vec<String> = tx
            .prepare(
                "SELECT target FROM drafts d WHERE hub = ?1 AND channel = ?2
                   AND target NOT LIKE '%#title'
                   AND ((scope = '' AND server_updated = 0) OR (dirty = 1 AND scope != ''))
                   AND NOT EXISTS (SELECT 1 FROM outbox o WHERE o.hub = d.hub
                       AND o.channel = d.channel AND o.kind = 'draft_save'
                       AND o.target = d.target AND o.state != 'sent')",
            )?
            .query_map(params![acct.hub, acct.channel], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for t in unsynced {
            if scope_of(&t, &acct.hub).is_some() || t.starts_with(LOOSE) {
                touch(&tx, acct, &t)?;
            } else {
                // A reply (local only): don't look at it again.
                tx.execute(
                    "UPDATE drafts SET server_updated = -1
                     WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                    params![acct.hub, acct.channel, t],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Opens a loose hub draft in its composer slot; whatever the slot held
    /// becomes a loose draft itself (kept, still synced). Returns the slot.
    pub fn resume_draft(&mut self, acct: &Account, target: &str) -> Result<Option<String>, Error> {
        let tx = self.conn.transaction()?;
        let Some((scope, extra)): Option<(String, String)> = tx
            .query_row(
                "SELECT scope, extra FROM drafts WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                params![acct.hub, acct.channel, target],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let Some(slot) = slot_of(&scope, &dm_to(&tx, &extra)?) else {
            return Ok(None);
        };
        let held: Option<String> = tx
            .query_row(
                "SELECT scope FROM drafts WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                params![acct.hub, acct.channel, slot],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(held_scope) = held {
            let parked = format!("{LOOSE}local-{}", new_key());
            if held_scope.is_empty()
                && let Some(s) = scope_of(&slot, &acct.hub)
            {
                tx.execute(
                    "UPDATE drafts SET scope = ?4 WHERE hub = ?1 AND channel = ?2 AND target = ?3",
                    params![acct.hub, acct.channel, slot, s],
                )?;
            }
            rename(&tx, acct, &slot, &parked)?;
        }
        rename(&tx, acct, target, &slot)?;
        tx.commit()?;
        Ok(Some(slot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB: &str = "https://hub.example";

    fn acct() -> Account {
        Account {
            hub: HUB.into(),
            channel: "me".into(),
        }
    }

    /// Unsent outbox rows: (id, kind, target, depends_on).
    fn rows(s: &Store) -> Vec<(i64, OutboxKind, String, Option<i64>)> {
        s.conn
            .prepare(
                "SELECT id, kind, target, depends_on FROM outbox WHERE state != 'sent' ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    OutboxKind::parse(&r.get::<_, String>(1)?),
                    r.get(2)?,
                    r.get(3)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn open(s: &Store, _a: &Account) -> Vec<(OutboxKind, String)> {
        rows(s).into_iter().map(|r| (r.1, r.2)).collect()
    }

    #[test]
    fn scopes_round_trip_like_the_web() {
        for (slot, scope) in [
            ("", "post:new"),
            ("note:", "note:new"),
            ("note:u1", "note:edit:https://hub.example/item/u1"),
            ("articles:", "article:new"),
            ("cards:u2", "card:edit:u2"),
            ("webpages:", "webpage:new"),
            ("wiki:My(20)Wiki/Home", "wiki:My(20)Wiki:Home"),
        ] {
            assert_eq!(scope_of(slot, HUB).as_deref(), Some(scope), "{slot}");
            assert_eq!(slot_of(scope, "").as_deref(), Some(slot), "{scope}");
        }
        assert_eq!(scope_of("dm:[\"x\"]", HUB).as_deref(), Some("dm:new"));
        assert_eq!(slot_of("dm:new", "[\"x\"]").as_deref(), Some("dm:[\"x\"]"));
        assert_eq!(scope_of("some-reply-uuid", HUB), None, "replies stay local");
        assert_eq!(scope_of("#title", HUB), None);
        assert_eq!(slot_of("post:reply:abc", ""), None);
        assert_eq!(slot_of("comment:abc", ""), None);
    }

    #[test]
    fn extra_is_kept_and_pushed_only_when_changed() {
        let s = Store::open_in_memory().unwrap();
        let a = acct();
        s.set_draft_extra(&a, "", r#"{"aclMode":"me"}"#).unwrap();
        assert_eq!(s.draft_extra(&a, "").unwrap(), "", "no draft, no extra");
        s.save_draft(&a, "", "hi").unwrap();
        s.set_draft_extra(&a, "", r#"{"aclMode":"me"}"#).unwrap();
        assert_eq!(s.draft_extra(&a, "").unwrap(), r#"{"aclMode":"me"}"#);
        let pushes = || {
            s.conn
                .query_row(
                    "SELECT count(*) FROM outbox WHERE kind = 'draft_save'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(pushes(), 1, "coalesced with the text's push");
    }

    #[test]
    fn dm_recipients_come_from_the_web_extra() {
        let s = Store::open_in_memory().unwrap();
        let extra = r#"{"to":[{"xid":"a","name":"A"},{"xid":"b/c"}],"bcc":[]}"#;
        assert_eq!(dm_to(&s.conn, extra).unwrap(), r#"["a","b/c"]"#);
        assert_eq!(dm_to(&s.conn, "").unwrap(), "[]");
    }

    #[test]
    fn edits_queue_one_push_and_a_send_deletes_the_hub_copy() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        s.save_draft(&a, "", "one").unwrap();
        s.save_draft(&a, "", "one two").unwrap();
        s.save_draft(&a, "#title", "T").unwrap();
        s.save_draft(&a, "reply-uuid", "a reply").unwrap();
        assert_eq!(open(&s, &a), vec![(OutboxKind::DraftSave, String::new())]);
        let push = s.draft_push(&a, "").unwrap().unwrap();
        assert_eq!(
            (push.scope.as_str(), push.title.as_str(), push.body.as_str()),
            ("post:new", "T", "one two")
        );
        let id = rows(&s)[0].0;
        assert!(
            s.draft_pushed(&a, id, "", "https://hub.example/item/m1", "one two")
                .unwrap()
        );
        // Seeding an edit isn't a draft; sending clears it and deletes the hub copy first.
        s.seed_draft(&a, "note:n1", "old text").unwrap();
        s.save_draft(&a, "", "").unwrap();
        assert_eq!(s.draft(&a, "#title").unwrap(), None);
        s.enqueue(
            &a,
            &crate::Action::Post {
                title: String::new(),
                body: "one two".into(),
                opts: String::new(),
            },
        )
        .unwrap();
        let r = rows(&s);
        assert_eq!(r[0].1, OutboxKind::DraftDelete);
        assert_eq!(r[0].2, "https://hub.example/item/m1");
        assert_eq!(r[1].1, OutboxKind::Post);
        assert_eq!(
            r[1].3,
            Some(r[0].0),
            "the post waits for the draft's delete"
        );
    }

    #[test]
    fn hub_drafts_sort_by_their_hub_date() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        let d = |mid: &str, updated: i64| DraftRow {
            mid: format!("{HUB}/item/{mid}"),
            scope: "post:new".into(),
            updated,
            body: mid.into(),
            ..Default::default()
        };
        s.merge_drafts(
            &a,
            &[d("old", 1_700_000_000_000), d("new", 1_800_000_000_000)],
        )
        .unwrap();
        let order: Vec<_> = s.drafts(&a).unwrap().into_iter().map(|r| r.1).collect();
        assert_eq!(order, ["new", "old"]);
    }

    #[test]
    fn merge_adds_updates_and_keeps_both_on_conflict() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        let d = |mid: &str, scope: &str, updated: i64, body: &str| DraftRow {
            mid: format!("{HUB}/item/{mid}"),
            scope: scope.into(),
            updated,
            body: body.into(),
            ..Default::default()
        };
        // A web draft arrives loose; resuming it moves it into the slot.
        assert_eq!(
            s.merge_drafts(
                &a,
                &[
                    d("w1", "post:new", 1, "from web"),
                    d("r", "post:reply:x", 1, "skip")
                ]
            )
            .unwrap(),
            1
        );
        assert_eq!(
            s.draft(&a, "draft:w1").unwrap().as_deref(),
            Some("from web")
        );
        s.save_draft(&a, "", "mine").unwrap();
        assert_eq!(s.resume_draft(&a, "draft:w1").unwrap().as_deref(), Some(""));
        assert_eq!(s.draft(&a, "").unwrap().as_deref(), Some("from web"));
        let parked: Vec<_> = s.drafts(&a).unwrap();
        assert!(
            parked
                .iter()
                .any(|(t, b, sc)| t.starts_with("draft:local-") && b == "mine" && sc == "post:new")
        );
        // The parked one's queued push followed it.
        assert!(
            open(&s, &a)
                .iter()
                .any(|(k, t)| *k == OutboxKind::DraftSave && t.starts_with("draft:local-"))
        );
        // Edited on the web, clean here: theirs wins.
        s.merge_drafts(&a, &[d("w1", "post:new", 2, "web v2")])
            .unwrap();
        assert_eq!(s.draft(&a, "").unwrap().as_deref(), Some("web v2"));
        // Edited on both sides: both kept.
        s.save_draft(&a, "", "local v3").unwrap();
        s.merge_drafts(&a, &[d("w1", "post:new", 3, "web v3")])
            .unwrap();
        assert_eq!(s.draft(&a, "").unwrap().as_deref(), Some("local v3"));
        assert_eq!(s.draft(&a, "draft:w1").unwrap().as_deref(), Some("web v3"));
        // Deleted on the web: gone here (it was clean).
        s.merge_drafts(&a, &[]).unwrap();
        assert_eq!(s.draft(&a, "draft:w1").unwrap(), None);
        assert_eq!(
            s.draft(&a, "").unwrap().as_deref(),
            Some("local v3"),
            "unsent text stays"
        );
    }

    #[test]
    fn old_local_drafts_get_pushed_once() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        for (t, b) in [("articles:", "pre-sync draft"), ("reply-uuid", "a reply")] {
            s.conn
                .execute(
                    "INSERT INTO drafts (hub, channel, target, body) VALUES (?1, ?2, ?3, ?4)",
                    params![a.hub, a.channel, t, b],
                )
                .unwrap();
        }
        s.seed_draft(&a, "note:n1", "an edit, untouched").unwrap();
        s.merge_drafts(&a, &[]).unwrap();
        s.merge_drafts(&a, &[]).unwrap();
        assert_eq!(
            open(&s, &a),
            vec![(OutboxKind::DraftSave, "articles:".to_owned())]
        );
    }
}
