//! Chat rooms of the account's own channel and their messages. Messages stay
//! cached after the hub expires them; queued sends live in the outbox
//! (kind `chat`, target = room id) until the hub has them.

use rusqlite::{OptionalExtension, params};

use crate::{Account, Error, Store};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatRoomRow {
    pub id: i64,
    pub name: String,
    /// Minutes until the hub deletes a message (0: never).
    pub expire: i64,
    pub in_room: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatMessageRow {
    pub id: i64,
    pub body: String,
    pub created: String,
    pub author_name: String,
    pub author_hash: String,
}

impl Store {
    pub fn replace_chat_rooms(
        &mut self,
        acct: &Account,
        rooms: &[ChatRoomRow],
    ) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM chat_rooms WHERE hub = ?1 AND channel = ?2",
            params![acct.hub, acct.channel],
        )?;
        for r in rooms {
            tx.execute(
                "INSERT INTO chat_rooms (hub, channel, id, name, expire, in_room) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![acct.hub, acct.channel, r.id, r.name, r.expire, r.in_room],
            )?;
        }
        // Messages of deleted rooms go with them.
        tx.execute(
            "DELETE FROM chat_messages WHERE hub = ?1 AND channel = ?2
               AND room NOT IN (SELECT id FROM chat_rooms WHERE hub = ?1 AND channel = ?2)",
            params![acct.hub, acct.channel],
        )?;
        tx.commit()
    }

    pub fn chat_rooms(&self, acct: &Account) -> Result<Vec<ChatRoomRow>, Error> {
        let mut st = self.conn.prepare(
            "SELECT id, name, expire, in_room FROM chat_rooms WHERE hub = ?1 AND channel = ?2
             ORDER BY name COLLATE NOCASE",
        )?;
        st.query_map(params![acct.hub, acct.channel], |r| {
            Ok(ChatRoomRow {
                id: r.get(0)?,
                name: r.get(1)?,
                expire: r.get(2)?,
                in_room: r.get(3)?,
            })
        })?
        .collect()
    }

    /// Adds messages (repeats are ignored) and records who is present.
    pub fn add_chat_messages(
        &mut self,
        acct: &Account,
        room: i64,
        msgs: &[ChatMessageRow],
        presence: &str,
        me: &str,
    ) -> Result<usize, Error> {
        let tx = self.conn.transaction()?;
        let mut added = 0;
        for m in msgs {
            added += tx.execute(
                "INSERT OR IGNORE INTO chat_messages (hub, channel, room, id, body, created, author_name, author_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![acct.hub, acct.channel, room, m.id, m.body, m.created, m.author_name, m.author_hash],
            )?;
        }
        tx.execute(
            "UPDATE chat_rooms SET presence = ?4, me = ?5 WHERE hub = ?1 AND channel = ?2 AND id = ?3",
            params![acct.hub, acct.channel, room, presence, me],
        )?;
        tx.commit()?;
        Ok(added)
    }

    /// The newest `limit` messages, oldest first.
    pub fn chat_messages(
        &self,
        acct: &Account,
        room: i64,
        limit: u32,
    ) -> Result<Vec<ChatMessageRow>, Error> {
        let mut st = self.conn.prepare(
            "SELECT * FROM (SELECT id, body, created, author_name, author_hash FROM chat_messages
               WHERE hub = ?1 AND channel = ?2 AND room = ?3 ORDER BY created DESC, id DESC LIMIT ?4)
             ORDER BY created, id",
        )?;
        st.query_map(params![acct.hub, acct.channel, room, limit], |r| {
            Ok(ChatMessageRow {
                id: r.get(0)?,
                body: r.get(1)?,
                created: r.get(2)?,
                author_name: r.get(3)?,
                author_hash: r.get(4)?,
            })
        })?
        .collect()
    }

    /// Who was present at the last poll, and our own xchan hash.
    pub fn chat_presence(&self, acct: &Account, room: i64) -> Result<(String, String), Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT presence, me FROM chat_rooms WHERE hub = ?1 AND channel = ?2 AND id = ?3",
                params![acct.hub, acct.channel, room],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default())
    }

    /// The `since` for the next poll: a second before the newest cached
    /// message (the hub filters strictly after, at 1-second resolution).
    /// The newest cached message id in a room (the hub's `after_id`).
    pub fn chat_last_id(&self, acct: &Account, room: i64) -> Result<Option<i64>, Error> {
        self.conn.query_row(
            "SELECT max(id) FROM chat_messages WHERE hub = ?1 AND channel = ?2 AND room = ?3",
            params![acct.hub, acct.channel, room],
            |r| r.get(0),
        )
    }

    pub fn chat_since(&self, acct: &Account, room: i64) -> Result<Option<String>, Error> {
        self.conn.query_row(
            "SELECT datetime(max(created), '-1 second') FROM chat_messages
             WHERE hub = ?1 AND channel = ?2 AND room = ?3",
            params![acct.hub, acct.channel, room],
            |r| r.get(0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::acct;

    fn m(id: i64, created: &str) -> ChatMessageRow {
        ChatMessageRow {
            id,
            body: format!("m{id}"),
            created: created.into(),
            ..Default::default()
        }
    }

    #[test]
    fn messages_dedupe_order_and_go_with_their_room() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        s.replace_chat_rooms(
            &a,
            &[ChatRoomRow {
                id: 7,
                name: "room".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        assert_eq!(s.chat_since(&a, 7).unwrap(), None);
        assert_eq!(s.chat_last_id(&a, 7).unwrap(), None);
        let first = [m(2, "2026-01-01 10:00:05"), m(1, "2026-01-01 10:00:00")];
        assert_eq!(s.add_chat_messages(&a, 7, &first, "Amy", "me").unwrap(), 2);
        // A poll from a second earlier repeats id 2: ignored.
        assert_eq!(
            s.add_chat_messages(
                &a,
                7,
                &[m(2, "2026-01-01 10:00:05"), m(3, "2026-01-01 10:00:05")],
                "",
                "me"
            )
            .unwrap(),
            1
        );
        let ids: Vec<_> = s
            .chat_messages(&a, 7, 2)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [2, 3], "newest two, oldest first");
        assert_eq!(
            s.chat_since(&a, 7).unwrap().as_deref(),
            Some("2026-01-01 10:00:04")
        );
        assert_eq!(
            s.chat_presence(&a, 7).unwrap(),
            (String::new(), "me".into())
        );
        s.replace_chat_rooms(&a, &[]).unwrap();
        assert!(s.chat_messages(&a, 7, 10).unwrap().is_empty());
    }
}
