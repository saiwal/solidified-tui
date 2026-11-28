//! Cached hub notifications and the `notified` dedupe table (SYNC-DESIGN A4).

use rusqlite::{OptionalExtension, Row, params};

use crate::{Account, Error, OutboxRow, Store};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NotificationRow {
    pub notify_id: i64,
    pub name: String,
    pub url: String,
    pub photo: String,
    /// Hub-local time as sent, `YYYY-MM-DD HH:MM:SS`.
    pub when: String,
    pub message: String,
    pub link: String,
    /// Item uuid for item notifications, else empty.
    pub b64mid: String,
    pub seen: bool,
}

const COLUMNS: &str = "notify_id, name, url, photo, when_text, message, link, b64mid, seen";

fn from_row(r: &Row) -> rusqlite::Result<NotificationRow> {
    Ok(NotificationRow {
        notify_id: r.get(0)?,
        name: r.get(1)?,
        url: r.get(2)?,
        photo: r.get(3)?,
        when: r.get(4)?,
        message: r.get(5)?,
        link: r.get(6)?,
        b64mid: r.get(7)?,
        seen: r.get(8)?,
    })
}

/// Desktop-alert key for a hub notification.
pub fn notify_key(notify_id: i64) -> String {
    format!("notify:{notify_id}")
}

/// Desktop-alert key for an outbox row that failed permanently.
pub fn outbox_failed_key(id: i64) -> String {
    format!("outbox_failed:{id}")
}

impl Store {
    /// Stores the hub's current window of notifications. A "mark seen" still
    /// queued in the outbox wins over the hub's `seen = false`, so the UI
    /// doesn't flip back before the outbox is flushed.
    pub fn upsert_notifications(
        &mut self,
        acct: &Account,
        rows: &[NotificationRow],
    ) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        let all_pending: bool = tx
            .query_row(
                "SELECT 1 FROM outbox WHERE hub = ?1 AND channel = ?2
                   AND kind = 'notify_all_seen' AND state != 'sent' LIMIT 1",
                params![acct.hub, acct.channel],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        for n in rows {
            let pending: bool = all_pending
                || tx
                    .query_row(
                        "SELECT 1 FROM outbox WHERE hub = ?1 AND channel = ?2
                           AND kind = 'notify_seen' AND target = ?3 AND state != 'sent' LIMIT 1",
                        params![acct.hub, acct.channel, n.notify_id.to_string()],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
            tx.execute(
                "INSERT INTO notifications (hub, channel, notify_id, name, url, photo, when_text,
                    message, link, b64mid, seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT (hub, channel, notify_id) DO UPDATE SET
                    name = excluded.name, url = excluded.url, photo = excluded.photo,
                    when_text = excluded.when_text, message = excluded.message,
                    link = excluded.link, b64mid = excluded.b64mid, seen = excluded.seen,
                    fetched_at = datetime('now')",
                params![
                    acct.hub,
                    acct.channel,
                    n.notify_id,
                    n.name,
                    n.url,
                    n.photo,
                    n.when,
                    n.message,
                    n.link,
                    n.b64mid,
                    n.seen || pending
                ],
            )?;
        }
        tx.commit()
    }

    /// Unseen first, newest first.
    pub fn notifications(&self, acct: &Account, limit: u32) -> Result<Vec<NotificationRow>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM notifications WHERE hub = ?1 AND channel = ?2
             ORDER BY seen, notify_id DESC LIMIT ?3"
        ))?;
        st.query_map(params![acct.hub, acct.channel, limit], from_row)?
            .collect()
    }

    pub fn unseen_count(&self, acct: &Account) -> Result<u32, Error> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM notifications WHERE hub = ?1 AND channel = ?2 AND seen = 0",
            params![acct.hub, acct.channel],
            |r| r.get(0),
        )
    }

    /// Unseen notifications not yet shown as a desktop alert, oldest first.
    pub fn unnotified(&self, acct: &Account) -> Result<Vec<NotificationRow>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM notifications n
             WHERE hub = ?1 AND channel = ?2 AND seen = 0
               AND NOT EXISTS (SELECT 1 FROM notified d WHERE d.hub = n.hub
                   AND d.channel = n.channel AND d.key = 'notify:' || n.notify_id)
             ORDER BY notify_id"
        ))?;
        st.query_map(params![acct.hub, acct.channel], from_row)?
            .collect()
    }

    /// Outbox rows that failed permanently and haven't been alerted yet.
    pub fn unnotified_failures(&self, acct: &Account) -> Result<Vec<OutboxRow>, Error> {
        Ok(self
            .outbox_open(acct)?
            .into_iter()
            .filter(|r| r.state == crate::OutboxState::Failed)
            .filter(|r| {
                !self
                    .is_notified(acct, &outbox_failed_key(r.id))
                    .unwrap_or(true)
            })
            .collect())
    }

    fn is_notified(&self, acct: &Account, key: &str) -> Result<bool, Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM notified WHERE hub = ?1 AND channel = ?2 AND key = ?3",
                params![acct.hub, acct.channel, key],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Records alerts as shown (or deliberately suppressed), so they never repeat.
    pub fn mark_notified(&mut self, acct: &Account, keys: &[String]) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        for k in keys {
            tx.execute(
                "INSERT OR IGNORE INTO notified (hub, channel, key) VALUES (?1, ?2, ?3)",
                params![acct.hub, acct.channel, k],
            )?;
        }
        tx.commit()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::Action;
    use crate::tests::acct;

    pub fn n(id: i64, seen: bool) -> NotificationRow {
        NotificationRow {
            notify_id: id,
            name: "Friend".into(),
            message: "commented on your post".into(),
            b64mid: "p1".into(),
            seen,
            ..Default::default()
        }
    }

    #[test]
    fn unnotified_dedupes_across_refetches() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        s.upsert_notifications(&a, &[n(1, false), n(2, false), n(3, true)])
            .unwrap();
        assert_eq!(s.unseen_count(&a).unwrap(), 2);
        let ids: Vec<_> = s
            .unnotified(&a)
            .unwrap()
            .iter()
            .map(|r| r.notify_id)
            .collect();
        assert_eq!(ids, [1, 2]);
        s.mark_notified(&a, &[notify_key(1), notify_key(2)])
            .unwrap();

        // The next poll returns the same rows plus a new one: only the new one alerts.
        s.upsert_notifications(&a, &[n(1, false), n(2, false), n(3, true), n(4, false)])
            .unwrap();
        let ids: Vec<_> = s
            .unnotified(&a)
            .unwrap()
            .iter()
            .map(|r| r.notify_id)
            .collect();
        assert_eq!(ids, [4]);
        let order: Vec<_> = s
            .notifications(&a, 10)
            .unwrap()
            .iter()
            .map(|r| r.notify_id)
            .collect();
        assert_eq!(order, [4, 2, 1, 3]);
    }

    #[test]
    fn queued_mark_seen_wins_over_a_stale_poll() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        s.upsert_notifications(&a, &[n(1, false), n(2, false)])
            .unwrap();
        s.enqueue(&a, &Action::NotifySeen { notify_id: 1 }).unwrap();
        assert_eq!(
            s.unseen_count(&a).unwrap(),
            0,
            "siblings about the same post go too"
        );
        s.upsert_notifications(&a, &[n(1, false), n(2, false)])
            .unwrap();
        assert_eq!(
            s.unseen_count(&a).unwrap(),
            1,
            "only the queued id is pinned"
        );

        s.enqueue(&a, &Action::NotifyAllSeen).unwrap();
        s.upsert_notifications(&a, &[n(1, false), n(2, false), n(5, false)])
            .unwrap();
        assert_eq!(s.unseen_count(&a).unwrap(), 0);
    }

    #[test]
    fn failed_outbox_rows_alert_once() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        let id = s
            .enqueue(
                &a,
                &Action::Post {
                    title: String::new(),
                    body: "x".into(),
                    opts: String::new(),
                },
            )
            .unwrap();
        assert!(s.claim(id).unwrap());
        s.set_failed(id, "rejected").unwrap();
        assert_eq!(s.unnotified_failures(&a).unwrap().len(), 1);
        s.mark_notified(&a, &[outbox_failed_key(id)]).unwrap();
        assert!(s.unnotified_failures(&a).unwrap().is_empty());
    }
}
