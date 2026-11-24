//! File-sync state (SYNC-DESIGN B1): the base of the three-way comparison,
//! one row per path ever synced, written only after an action fully succeeds.

use rusqlite::{OptionalExtension, Row, params};

use crate::{Error, Store};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileState {
    /// NFC + case-folded relative path: the identity across sides.
    pub key: String,
    /// Local relative path (NFC), `/`-separated.
    pub path: String,
    /// Remote relative path as the server spells it.
    pub remote_path: String,
    pub is_dir: bool,
    /// DAV ETag: a stable resource id on Hubzilla, not a version.
    pub remote_id: String,
    pub remote_size: u64,
    pub remote_mtime: i64,
    pub local_size: u64,
    pub local_mtime: i64,
    /// BLAKE3 hex of the content at the last sync.
    pub local_hash: String,
    /// `synced` | `error` | `unsyncable` | `conflict`.
    pub state: String,
    pub error: String,
    pub retry_at: i64,
}

/// A root's last pass, for status displays.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RootStatus {
    pub root: String,
    /// Unix seconds of the last finished pass.
    pub at: i64,
    /// One-line summary of the last pass.
    pub summary: String,
    /// Deletes waiting for confirmation (SYNC-DESIGN B8).
    pub held_deletes: u32,
    /// Why the last pass stopped early, if it did.
    pub error: String,
}

const COLUMNS: &str = "key, path, remote_path, is_dir, remote_id, remote_size, remote_mtime,
    local_size, local_mtime, local_hash, state, error, retry_at";

fn from_row(r: &Row) -> rusqlite::Result<FileState> {
    Ok(FileState {
        key: r.get(0)?,
        path: r.get(1)?,
        remote_path: r.get(2)?,
        is_dir: r.get(3)?,
        remote_id: r.get(4)?,
        remote_size: r.get::<_, i64>(5)? as u64,
        remote_mtime: r.get(6)?,
        local_size: r.get::<_, i64>(7)? as u64,
        local_mtime: r.get(8)?,
        local_hash: r.get(9)?,
        state: r.get(10)?,
        error: r.get(11)?,
        retry_at: r.get(12)?,
    })
}

impl Store {
    pub fn file_states(&self, root: &str) -> Result<Vec<FileState>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM file_state WHERE root = ?1 ORDER BY key"
        ))?;
        st.query_map([root], from_row)?.collect()
    }

    pub fn file_state(&self, root: &str, key: &str) -> Result<Option<FileState>, Error> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM file_state WHERE root = ?1 AND key = ?2"),
                params![root, key],
                from_row,
            )
            .optional()
    }

    pub fn put_file_state(&self, root: &str, f: &FileState) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO file_state (root, key, path, remote_path, is_dir, remote_id, remote_size,
                remote_mtime, local_size, local_mtime, local_hash, state, error, retry_at, has_base)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 1)
             ON CONFLICT (root, key) DO UPDATE SET
                path = excluded.path, remote_path = excluded.remote_path, is_dir = excluded.is_dir,
                remote_id = excluded.remote_id, remote_size = excluded.remote_size,
                remote_mtime = excluded.remote_mtime, local_size = excluded.local_size,
                local_mtime = excluded.local_mtime, local_hash = excluded.local_hash,
                state = excluded.state, error = excluded.error, retry_at = excluded.retry_at,
                has_base = 1, last_synced = datetime('now')",
            params![
                root,
                f.key,
                f.path,
                f.remote_path,
                f.is_dir,
                f.remote_id,
                f.remote_size as i64,
                f.remote_mtime,
                f.local_size as i64,
                f.local_mtime,
                f.local_hash,
                f.state,
                f.error,
                f.retry_at
            ],
        )?;
        Ok(())
    }

    pub fn drop_file_state(&self, root: &str, key: &str) -> Result<(), Error> {
        self.conn.execute(
            "DELETE FROM file_state WHERE root = ?1 AND key = ?2",
            params![root, key],
        )?;
        Ok(())
    }

    /// Marks a path `error`/`unsyncable`/`conflict` without touching its base,
    /// creating a placeholder row (no base) if it was never synced.
    pub fn mark_file(
        &self,
        root: &str,
        key: &str,
        path: &str,
        state: &str,
        error: &str,
        retry_at: i64,
    ) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO file_state (root, key, path, remote_path, is_dir, state, error, retry_at, has_base)
             VALUES (?1, ?2, ?3, ?3, 0, ?4, ?5, ?6, 0)
             ON CONFLICT (root, key) DO UPDATE SET state = excluded.state,
                error = excluded.error, retry_at = excluded.retry_at",
            params![root, key, path, state, error, retry_at],
        )?;
        Ok(())
    }

    /// Paths with a real base (synced at least once). Placeholder rows from
    /// `mark_file` are excluded: they must not look like "deleted on both sides".
    pub fn file_bases(&self, root: &str) -> Result<Vec<FileState>, Error> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM file_state WHERE root = ?1 AND has_base = 1 ORDER BY key"
        ))?;
        st.query_map([root], from_row)?.collect()
    }

    pub fn put_root_status(&self, s: &RootStatus) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO file_roots (root, at, summary, held_deletes, error) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (root) DO UPDATE SET at = excluded.at, summary = excluded.summary,
                held_deletes = excluded.held_deletes, error = excluded.error",
            params![s.root, s.at, s.summary, s.held_deletes, s.error],
        )?;
        Ok(())
    }

    pub fn root_status(&self, root: &str) -> Result<Option<RootStatus>, Error> {
        self.conn
            .query_row(
                "SELECT root, at, summary, held_deletes, error FROM file_roots WHERE root = ?1",
                [root],
                |r| {
                    Ok(RootStatus {
                        root: r.get(0)?,
                        at: r.get(1)?,
                        summary: r.get(2)?,
                        held_deletes: r.get(3)?,
                        error: r.get(4)?,
                    })
                },
            )
            .optional()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fs(key: &str) -> FileState {
        FileState {
            key: key.into(),
            path: key.into(),
            remote_path: key.into(),
            local_hash: "h".into(),
            state: "synced".into(),
            ..Default::default()
        }
    }

    #[test]
    fn base_rows_and_placeholders() {
        let s = Store::open_in_memory().unwrap();
        s.put_file_state("r", &fs("a.txt")).unwrap();
        s.put_file_state(
            "r",
            &FileState {
                remote_size: 9,
                ..fs("a.txt")
            },
        )
        .unwrap();
        s.put_file_state("other", &fs("b.txt")).unwrap();
        assert_eq!(s.file_bases("r").unwrap().len(), 1);
        assert_eq!(s.file_state("r", "a.txt").unwrap().unwrap().remote_size, 9);

        // A never-synced path marked unsyncable is visible, but not a base.
        s.mark_file("r", "con.txt", "CON.txt", "unsyncable", "reserved name", 0)
            .unwrap();
        assert_eq!(s.file_states("r").unwrap().len(), 2);
        assert_eq!(s.file_bases("r").unwrap().len(), 1);
        // Marking a synced path keeps its base.
        s.mark_file("r", "a.txt", "a.txt", "error", "502", 100)
            .unwrap();
        let a = s.file_state("r", "a.txt").unwrap().unwrap();
        assert_eq!(
            (a.state.as_str(), a.remote_size, a.retry_at),
            ("error", 9, 100)
        );
        assert_eq!(s.file_bases("r").unwrap().len(), 1);

        s.drop_file_state("r", "a.txt").unwrap();
        assert!(s.file_bases("r").unwrap().is_empty());

        s.put_root_status(&RootStatus {
            root: "r".into(),
            at: 5,
            summary: "ok".into(),
            held_deletes: 3,
            error: String::new(),
        })
        .unwrap();
        assert_eq!(s.root_status("r").unwrap().unwrap().held_deletes, 3);
    }
}
