//! The three-way decision (SYNC-DESIGN B3/B4): base (last synced state) vs
//! local vs remote → what to do. Pure, so every cell of the table is a test.

/// What a path is on one side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

/// The last synced state of a path (a `file_state` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    pub kind: Kind,
    pub local_size: u64,
    pub local_mtime: i64,
    pub local_hash: String,
    pub remote_size: u64,
    pub remote_mtime: i64,
}

/// The local side now. `hash` is filled in by the scanner only when
/// size or mtime differ from the base (hashing everything every scan is slow).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
    pub hash: Option<String>,
}

/// The remote side now, from a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
}

/// SYNC-DESIGN B3 predicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Same,
    Changed,
    /// No base, exists now.
    New,
    /// Base, gone now.
    Deleted,
    /// No base, not there.
    Absent,
}

/// A file is changed locally only if size/mtime differ **and** the content
/// hash differs: a touch (`mtime` only) is not a change.
pub fn local_change(base: Option<&Base>, local: Option<&Local>) -> Change {
    match (base, local) {
        (None, None) => Change::Absent,
        (None, Some(_)) => Change::New,
        (Some(_), None) => Change::Deleted,
        (Some(b), Some(l)) => {
            if l.kind == Kind::Dir {
                return Change::Same;
            }
            if l.size == b.local_size && l.mtime == b.local_mtime {
                return Change::Same;
            }
            match &l.hash {
                Some(h) if *h == b.local_hash => Change::Same,
                _ => Change::Changed,
            }
        }
    }
}

/// Remote changes are seen through `(size, mtime)` only: Hubzilla's ETag is a
/// resource id that survives content changes (API-ASSUMPTIONS §10a).
pub fn remote_change(base: Option<&Base>, remote: Option<&Remote>) -> Change {
    match (base, remote) {
        (None, None) => Change::Absent,
        (None, Some(_)) => Change::New,
        (Some(_), None) => Change::Deleted,
        (Some(b), Some(r)) => {
            if r.kind == Kind::Dir || (r.size == b.remote_size && r.mtime == b.remote_mtime) {
                Change::Same
            } else {
                Change::Changed
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// `create_only`: `If-None-Match: *` (a 412 means it appeared meanwhile: re-plan as #12).
    Upload {
        create_only: bool,
    },
    Download,
    /// Both sides have content and no common version: download to a temp file
    /// and compare hashes; equal → record base, different → conflict copy.
    DownloadCompare,
    /// Guarded (SYNC-DESIGN B8).
    DeleteRemote,
    /// Into the local trash, never unlinked. Guarded.
    TrashLocal,
    /// Both sides gone: forget the path.
    DropBase,
    MkdirLocal,
    MkdirRemote,
    /// Only if empty once this pass's children are done (B4, directories).
    RmdirLocal,
    RmdirRemote,
    /// File on one side, folder on the other: the local entry is renamed (B4 #13).
    TypeConflict,
}

/// SYNC-DESIGN B4. `base_kind` is what the path was when last synced.
pub fn decide(base: Option<&Base>, local: Option<&Local>, remote: Option<&Remote>) -> Action {
    use Action::*;
    use Change::*;

    // #13: a file on one side and a folder on the other.
    if let (Some(l), Some(r)) = (local, remote)
        && l.kind != r.kind
    {
        return TypeConflict;
    }
    let kind = local
        .map(|l| l.kind)
        .or(remote.map(|r| r.kind))
        .or(base.map(|b| b.kind))
        .unwrap_or(Kind::File);
    let (l, r) = (local_change(base, local), remote_change(base, remote));

    if kind == Kind::Dir {
        return match (l, r) {
            (New, Absent) => MkdirRemote,
            (Absent, New) => MkdirLocal,
            (Deleted, Same) => RmdirRemote,
            (Same, Deleted) => RmdirLocal,
            (Deleted, Deleted) => DropBase,
            _ => Nothing, // both there (New/New included): nothing to do for the folder itself
        };
    }

    match (l, r) {
        // With a base (#1–#9).
        (Same, Same) => Nothing,
        (Changed, Same) => Upload { create_only: false },
        (Same, Changed) => Download,
        (Changed, Changed) => DownloadCompare,
        (Deleted, Same) => DeleteRemote,
        (Deleted, Changed) => Download, // keep the changed copy, restore locally
        (Same, Deleted) => TrashLocal,
        (Changed, Deleted) => Upload { create_only: true }, // restore remotely
        (Deleted, Deleted) => DropBase,
        // Without a base (#10–#12).
        (New, Absent) => Upload { create_only: true },
        (Absent, New) => Download,
        (New, New) => DownloadCompare,
        // Mixed base/no-base pairs can't happen (both sides share the base);
        // (Absent, Absent) means nothing exists anywhere.
        _ => Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::Action::*;
    use super::*;

    fn base() -> Base {
        Base {
            kind: Kind::File,
            local_size: 10,
            local_mtime: 100,
            local_hash: "h0".into(),
            remote_size: 10,
            remote_mtime: 500,
        }
    }
    fn l_same() -> Local {
        Local {
            kind: Kind::File,
            size: 10,
            mtime: 100,
            hash: None,
        }
    }
    fn l_changed() -> Local {
        Local {
            kind: Kind::File,
            size: 12,
            mtime: 200,
            hash: Some("h1".into()),
        }
    }
    fn r_same() -> Remote {
        Remote {
            kind: Kind::File,
            size: 10,
            mtime: 500,
        }
    }
    fn r_changed() -> Remote {
        Remote {
            kind: Kind::File,
            size: 10,
            mtime: 900,
        }
    }

    type Case = (
        &'static str,
        Option<Base>,
        Option<Local>,
        Option<Remote>,
        Action,
    );

    /// Every row of SYNC-DESIGN B4, in order.
    #[test]
    fn decision_table() {
        let b = Some(base());
        let cases: [Case; 12] = [
            (
                "#1 same/same",
                b.clone(),
                Some(l_same()),
                Some(r_same()),
                Nothing,
            ),
            (
                "#2 changed/same",
                b.clone(),
                Some(l_changed()),
                Some(r_same()),
                Upload { create_only: false },
            ),
            (
                "#3 same/changed",
                b.clone(),
                Some(l_same()),
                Some(r_changed()),
                Download,
            ),
            (
                "#4 changed/changed",
                b.clone(),
                Some(l_changed()),
                Some(r_changed()),
                DownloadCompare,
            ),
            (
                "#5 deleted/same",
                b.clone(),
                None,
                Some(r_same()),
                DeleteRemote,
            ),
            (
                "#6 deleted/changed",
                b.clone(),
                None,
                Some(r_changed()),
                Download,
            ),
            (
                "#7 same/deleted",
                b.clone(),
                Some(l_same()),
                None,
                TrashLocal,
            ),
            (
                "#8 changed/deleted",
                b.clone(),
                Some(l_changed()),
                None,
                Upload { create_only: true },
            ),
            ("#9 deleted/deleted", b.clone(), None, None, DropBase),
            (
                "#10 new/absent",
                None,
                Some(l_changed()),
                None,
                Upload { create_only: true },
            ),
            ("#11 absent/new", None, None, Some(r_same()), Download),
            (
                "#12 new/new",
                None,
                Some(l_same()),
                Some(r_same()),
                DownloadCompare,
            ),
        ];
        for (name, b, l, r, want) in cases {
            assert_eq!(decide(b.as_ref(), l.as_ref(), r.as_ref()), want, "{name}");
        }
    }

    #[test]
    fn type_change_conflicts() {
        let dir_l = Local {
            kind: Kind::Dir,
            size: 0,
            mtime: 0,
            hash: None,
        };
        let dir_r = Remote {
            kind: Kind::Dir,
            size: 0,
            mtime: 0,
        };
        assert_eq!(
            decide(Some(&base()), Some(&dir_l), Some(&r_same())),
            TypeConflict,
            "#13 dir/file"
        );
        assert_eq!(
            decide(None, Some(&l_same()), Some(&dir_r)),
            TypeConflict,
            "#13 file/dir"
        );
    }

    #[test]
    fn touch_is_not_a_change() {
        // mtime moved, content identical (hash equals base): nothing to upload.
        let touched = Local {
            kind: Kind::File,
            size: 10,
            mtime: 999,
            hash: Some("h0".into()),
        };
        assert_eq!(local_change(Some(&base()), Some(&touched)), Change::Same);
        assert_eq!(
            decide(Some(&base()), Some(&touched), Some(&r_same())),
            Nothing
        );
        // Same size, new mtime, different content: a change.
        let edited = Local {
            kind: Kind::File,
            size: 10,
            mtime: 999,
            hash: Some("h9".into()),
        };
        assert_eq!(local_change(Some(&base()), Some(&edited)), Change::Changed);
    }

    #[test]
    fn directories() {
        let dir_base = Base {
            kind: Kind::Dir,
            ..base()
        };
        let dl = Local {
            kind: Kind::Dir,
            size: 0,
            mtime: 7,
            hash: None,
        };
        let dr = Remote {
            kind: Kind::Dir,
            size: 0,
            mtime: 8,
        };
        assert_eq!(decide(None, Some(&dl), None), MkdirRemote);
        assert_eq!(decide(None, None, Some(&dr)), MkdirLocal);
        assert_eq!(decide(Some(&dir_base), None, Some(&dr)), RmdirRemote);
        assert_eq!(decide(Some(&dir_base), Some(&dl), None), RmdirLocal);
        assert_eq!(decide(Some(&dir_base), None, None), DropBase);
        // A folder's own mtime changing (children changed) is not an action.
        assert_eq!(decide(Some(&dir_base), Some(&dl), Some(&dr)), Nothing);
        assert_eq!(decide(None, Some(&dl), Some(&dr)), Nothing);
    }
}
