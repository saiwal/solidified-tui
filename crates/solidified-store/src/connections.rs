//! Cached connections (SYNC-DESIGN A1: refreshed every 6 h and after a
//! connection write), replaced as a whole on each refresh.

use rusqlite::{OptionalExtension, Row, params};

use crate::{Account, Error, Store};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConnectionRow {
    pub id: i64,
    pub name: String,
    pub address: String,
    pub url: String,
    pub photo: String,
    pub network: String,
    pub is_forum: bool,
    pub connected: String,
    pub role: String,
    pub pending: bool,
    /// JSON array of status flags (`["pending"]`, `["blocked"]`…).
    pub status: String,
    pub unreachable: bool,
}

const COLUMNS: &str = "id, name, address, url, photo, network, is_forum, connected, role, pending, status, unreachable";

fn from_row(r: &Row) -> rusqlite::Result<ConnectionRow> {
    Ok(ConnectionRow {
        id: r.get(0)?,
        name: r.get(1)?,
        address: r.get(2)?,
        url: r.get(3)?,
        photo: r.get(4)?,
        network: r.get(5)?,
        is_forum: r.get(6)?,
        connected: r.get(7)?,
        role: r.get(8)?,
        pending: r.get(9)?,
        status: r.get(10)?,
        unreachable: r.get(11)?,
    })
}

impl Store {
    /// Replaces the account's cached connections with a fresh full list. An
    /// approval still queued keeps its row non-pending until it's sent.
    pub fn replace_connections(
        &mut self,
        acct: &Account,
        rows: &[ConnectionRow],
    ) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM connections WHERE hub = ?1 AND channel = ?2",
            params![acct.hub, acct.channel],
        )?;
        for c in rows {
            let approving: bool = tx
                .query_row(
                    "SELECT 1 FROM outbox WHERE hub = ?1 AND channel = ?2 AND kind = 'approve'
                       AND target = ?3 AND state != 'sent' LIMIT 1",
                    params![acct.hub, acct.channel, c.id.to_string()],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            tx.execute(
                "INSERT INTO connections (hub, channel, id, name, address, url, photo, network,
                    is_forum, connected, role, pending, status, unreachable)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    acct.hub,
                    acct.channel,
                    c.id,
                    c.name,
                    c.address,
                    c.url,
                    c.photo,
                    c.network,
                    c.is_forum,
                    c.connected,
                    c.role,
                    c.pending && !approving,
                    c.status,
                    c.unreachable
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO cursors (hub, channel, resource, value) VALUES (?1, ?2, 'connections', datetime('now'))
             ON CONFLICT (hub, channel, resource) DO UPDATE SET value = excluded.value",
            params![acct.hub, acct.channel],
        )?;
        tx.commit()
    }

    /// Pending requests first, then by name.
    pub fn connections(&self, acct: &Account) -> Result<Vec<ConnectionRow>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM connections WHERE hub = ?1 AND channel = ?2
             ORDER BY pending DESC, name COLLATE NOCASE"
        ))?;
        st.query_map(params![acct.hub, acct.channel], from_row)?
            .collect()
    }

    /// Seconds since the list was last refreshed (`None`: never).
    pub fn connections_age(&self, acct: &Account) -> Result<Option<i64>, Error> {
        self.conn
            .query_row(
                "SELECT CAST(strftime('%s', 'now') - strftime('%s', value) AS INTEGER) FROM cursors
                 WHERE hub = ?1 AND channel = ?2 AND resource = 'connections'",
                params![acct.hub, acct.channel],
                |r| r.get(0),
            )
            .optional()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Action;
    use crate::tests::acct;

    fn c(id: i64, name: &str, pending: bool) -> ConnectionRow {
        ConnectionRow {
            id,
            name: name.into(),
            address: format!("{name}@hub"),
            pending,
            status: "[]".into(),
            ..Default::default()
        }
    }

    #[test]
    fn replace_orders_and_queued_approvals_stick() {
        let mut s = Store::open_in_memory().unwrap();
        let a = acct();
        assert_eq!(s.connections_age(&a).unwrap(), None);
        s.replace_connections(
            &a,
            &[c(1, "zed", false), c(2, "Amy", false), c(3, "bob", true)],
        )
        .unwrap();
        let names: Vec<_> = s
            .connections(&a)
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(
            names,
            ["bob", "Amy", "zed"],
            "pending first, then by name, any case"
        );
        assert!(s.connections_age(&a).unwrap().is_some_and(|age| age < 5));

        s.enqueue(&a, &Action::Approve { id: 3 }).unwrap();
        let bob = s
            .connections(&a)
            .unwrap()
            .into_iter()
            .find(|c| c.id == 3)
            .unwrap();
        assert!(!bob.pending, "approval shows at once");
        // A refresh before the approval is sent doesn't bring "pending" back.
        s.replace_connections(&a, &[c(3, "bob", true)]).unwrap();
        assert!(!s.connections(&a).unwrap()[0].pending);
    }
}
