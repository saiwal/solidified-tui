//! One sync pass of a root (SYNC-DESIGN Part B): scan both sides, decide per
//! path against the last synced base, then act, recording each success.
//!
//! Safety (B2, B5–B8): root-unavailable guards before anything else; deletes
//! held above a threshold; local deletes go to a dated trash; conflicts keep
//! both copies; downloads land via temp file + fsync + rename; an upload first
//! re-checks the remote. Base rows are only written after an action succeeds,
//! so an interrupted pass simply resumes next time.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};

use solidified_api::{ApiError, AuthProvider};
use solidified_store::{FileState, Store};

use crate::decide::{self, Action, Base, Kind, Local, Remote};
use crate::paths::{key, nfc};
use crate::{Dav, DavError, Depth, Entry};

/// A configured sync root.
#[derive(Debug, Clone)]
pub struct Root {
    /// Stable id for the store (file_state.root).
    pub id: String,
    /// Local folder.
    pub local: PathBuf,
    /// Folder under the channel's DAV root; `""` is the whole cloud.
    pub remote: String,
    /// Where local deletes go: `<trash>/<YYYY-MM-DD>/<path>`.
    pub trash: PathBuf,
    /// For conflict copy names (`name (conflict <host> <date>).ext`).
    pub host: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Run deletes even above the guard threshold (the user confirmed).
    pub confirm_deletes: bool,
    /// Unix seconds; for retry times and dates.
    pub now: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub uploaded: usize,
    pub downloaded: usize,
    pub remote_deleted: usize,
    pub trashed: usize,
    pub dirs: usize,
    pub conflicts: usize,
    pub unsyncable: usize,
    pub errors: usize,
    /// Deletes waiting for confirmation (B8).
    pub held_deletes: usize,
    /// Why the pass stopped before doing anything (guards) or midway (auth, network).
    pub aborted: Option<String>,
}

impl Report {
    pub fn summary(&self) -> String {
        if let Some(a) = &self.aborted {
            return format!("stopped: {a}");
        }
        let mut parts = Vec::new();
        for (n, what) in [
            (self.uploaded, "uploaded"),
            (self.downloaded, "downloaded"),
            (self.remote_deleted, "deleted on the hub"),
            (self.trashed, "moved to trash"),
            (self.dirs, "folders"),
            (self.conflicts, "conflicts"),
            (self.unsyncable, "unsyncable"),
            (self.errors, "errors"),
            (self.held_deletes, "deletes held"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        if parts.is_empty() {
            "up to date".into()
        } else {
            parts.join(", ")
        }
    }

    /// Anything changed on either side (for "changed" events).
    pub fn changed(&self) -> bool {
        self.uploaded
            + self.downloaded
            + self.remote_deleted
            + self.trashed
            + self.dirs
            + self.conflicts
            > 0
    }
}

/// Files whose `(size, mtime)` look unchanged are not hashed; more than this
/// many base files vanishing at once on an empty local root means "unmounted".
const EMPTY_ROOT_GUARD: usize = 10;
const GUARD_MAX: usize = 50;
const RETRY_ERROR: i64 = 300;
const RETRY_UNSYNCABLE: i64 = 24 * 3600;

#[derive(Debug, Clone)]
struct LocalEntry {
    /// NFC relative path.
    path: String,
    /// Actual on-disk path (may be NFD on macOS).
    os: PathBuf,
    kind: Kind,
    size: u64,
    mtime: i64,
}

/// Built-in ignores (B5); never synced in either direction.
fn ignored(name: &str) -> bool {
    name.starts_with(".solidified-part-")
        || matches!(
            name,
            ".DS_Store" | "Thumbs.db" | "desktop.ini" | ".solidifiedignore"
        )
        || name.starts_with("~$")
        || name.ends_with(".tmp")
        || name.ends_with(".swp")
}

/// A reason this name can't exist locally (B5), checked before downloading.
fn local_name_problem(name: &str) -> Option<&'static str> {
    if name.len() > 255 {
        return Some("name longer than 255 bytes");
    }
    if cfg!(windows) {
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit());
        if reserved {
            return Some("reserved name on Windows");
        }
        if name
            .chars()
            .any(|c| "<>:\"|?*\\".contains(c) || (c as u32) < 32)
        {
            return Some("character not allowed on Windows");
        }
        if name.ends_with('.') || name.ends_with(' ') {
            return Some("trailing dot or space not allowed on Windows");
        }
    }
    None
}

fn mtime_of(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// Walks the local root. Symlinks and non-UTF-8 names are reported, not followed.
/// Scanned entries, and skipped paths with the reason.
type Scan = (Vec<LocalEntry>, Vec<(String, &'static str)>);

fn scan_local(root: &Path) -> std::io::Result<Scan> {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let Some(name) = e.file_name().to_str().map(nfc) else {
                skipped.push((
                    format!("{rel}/{:?}", e.file_name()),
                    "name is not valid UTF-8",
                ));
                continue;
            };
            if ignored(&name) {
                continue;
            }
            let path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let ft = e.file_type()?;
            if ft.is_symlink() {
                skipped.push((path, "symbolic links are not synced"));
                continue;
            }
            let m = e.metadata()?;
            if ft.is_dir() {
                stack.push((e.path(), path.clone()));
                out.push(LocalEntry {
                    path,
                    os: e.path(),
                    kind: Kind::Dir,
                    size: 0,
                    mtime: mtime_of(&m),
                });
            } else if ft.is_file() {
                out.push(LocalEntry {
                    path,
                    os: e.path(),
                    kind: Kind::File,
                    size: m.len(),
                    mtime: mtime_of(&m),
                });
            }
        }
    }
    Ok((out, skipped))
}

fn hash_file(p: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(p)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().to_hex().to_string())
}

/// Hashing reads whole files: off the async thread.
async fn hash_async(p: &Path) -> Result<String, DavError> {
    let p = p.to_path_buf();
    tokio::task::spawn_blocking(move || hash_file(&p))
        .await
        .map_err(|e| DavError::Io(std::io::Error::other(e)))?
        .map_err(DavError::Io)
}

/// `YYYY-MM-DD` (UTC) for unix seconds.
pub fn date(unix: i64) -> String {
    let z = unix.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `dir/name (conflict host 2026-11-23).ext`, made unique with ` 2`, ` 3`…
/// against `taken` keys (both sides). Dotfiles and dotless names get no extension split.
pub fn conflict_path(path: &str, host: &str, day: &str, taken: &HashSet<String>) -> String {
    let (dir, name) = match path.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), path),
    };
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let host: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    for i in 1.. {
        let n = if i == 1 {
            String::new()
        } else {
            format!(" {i}")
        };
        let cand = format!("{dir}{stem} (conflict {host} {day}{n}){ext}");
        if !taken.contains(&key(&cand)) {
            return cand;
        }
    }
    unreachable!()
}

/// A free path: `p`, else `p 2`, `p 3`… (before the extension).
fn unique(p: &Path) -> PathBuf {
    if !p.exists() {
        return p.to_path_buf();
    }
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_owned();
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    (2..)
        .map(|i| p.with_file_name(format!("{stem} {i}{ext}")))
        .find(|c| !c.exists())
        .expect("some name is free")
}

/// One path's decision, with everything execution needs.
#[derive(Debug, Clone)]
struct Planned {
    key: String,
    action: Action,
    base: Option<FileState>,
    local: Option<LocalEntry>,
    remote: Option<Entry>,
}

fn to_base(f: &FileState) -> Base {
    Base {
        kind: if f.is_dir { Kind::Dir } else { Kind::File },
        local_size: f.local_size,
        local_mtime: f.local_mtime,
        local_hash: f.local_hash.clone(),
        remote_size: f.remote_size,
        remote_mtime: f.remote_mtime,
    }
}

fn is_delete(a: Action) -> bool {
    matches!(
        a,
        Action::DeleteRemote | Action::TrashLocal | Action::RmdirRemote | Action::RmdirLocal
    )
}

/// Plans a pass (pure). `hashes` holds content hashes for local files whose
/// size/mtime differ from their base. Returns the plan and how many deletes
/// were held back by the guard.
fn plan(
    bases: &HashMap<String, FileState>,
    locals: &HashMap<String, LocalEntry>,
    remotes: &HashMap<String, Entry>,
    hashes: &HashMap<String, String>,
    confirm_deletes: bool,
) -> (Vec<Planned>, usize) {
    let keys: BTreeMap<&String, ()> = bases
        .keys()
        .chain(locals.keys())
        .chain(remotes.keys())
        .map(|k| (k, ()))
        .collect();
    let mut planned: Vec<Planned> = keys
        .into_keys()
        .map(|k| {
            let base = bases.get(k).cloned();
            let local = locals.get(k).cloned();
            let remote = remotes.get(k).cloned();
            let action = decide::decide(
                base.as_ref().map(to_base).as_ref(),
                local
                    .as_ref()
                    .map(|l| Local {
                        kind: l.kind,
                        size: l.size,
                        mtime: l.mtime,
                        hash: hashes.get(k).cloned(),
                    })
                    .as_ref(),
                remote
                    .as_ref()
                    .map(|r| Remote {
                        kind: if r.is_dir { Kind::Dir } else { Kind::File },
                        size: r.size,
                        mtime: r.mtime.unwrap_or(0),
                    })
                    .as_ref(),
            );
            Planned {
                key: k.clone(),
                action,
                base,
                local,
                remote,
            }
        })
        .collect();

    // A folder is not deleted while something inside it is being kept or
    // created on the other side: restore the folder instead (B4, directories).
    let keeps: Vec<(String, Action)> = planned.iter().map(|p| (p.key.clone(), p.action)).collect();
    for p in planned.iter_mut() {
        let prefix = format!("{}/", p.key);
        let under = |want: &[Action]| {
            keeps
                .iter()
                .any(|(k, a)| k.starts_with(&prefix) && want.contains(a))
        };
        match p.action {
            Action::RmdirRemote
                if under(&[
                    Action::Download,
                    Action::DownloadCompare,
                    Action::MkdirLocal,
                ]) =>
            {
                p.action = Action::MkdirLocal
            }
            Action::RmdirLocal
                if under(&[
                    Action::Upload { create_only: true },
                    Action::Upload { create_only: false },
                    Action::DownloadCompare,
                    Action::MkdirRemote,
                ]) =>
            {
                p.action = Action::MkdirRemote
            }
            _ => {}
        }
    }

    // Mass-delete guard (B8).
    let deletes = planned.iter().filter(|p| is_delete(p.action)).count();
    let tracked = bases.len().max(1);
    let over = deletes > GUARD_MAX || (deletes * 5 > tracked && deletes > 5);
    let mut held = 0;
    if over && !confirm_deletes {
        for p in planned.iter_mut().filter(|p| is_delete(p.action)) {
            p.action = Action::Nothing;
            held += 1;
        }
    }
    (planned, held)
}

fn depth(k: &str) -> usize {
    k.matches('/').count()
}

/// Runs one pass of `root`.
pub async fn sync_root<A: AuthProvider>(
    dav: &Dav<A>,
    store: &Store,
    root: &Root,
    opts: Options,
) -> Report {
    let mut report = Report::default();
    match pass(dav, store, root, opts, &mut report).await {
        Ok(()) => {}
        Err(e) => report.aborted = Some(e.to_string()),
    }
    report
}

async fn pass<A: AuthProvider>(
    dav: &Dav<A>,
    store: &Store,
    root: &Root,
    opts: Options,
    report: &mut Report,
) -> Result<(), DavError> {
    let bases: HashMap<String, FileState> = store
        .file_bases(&root.id)
        .map_err(|e| DavError::Io(std::io::Error::other(e)))?
        .into_iter()
        .map(|f| (f.key.clone(), f))
        .collect();
    let base_files = bases.values().filter(|b| !b.is_dir).count();

    // Root guards (B2): never read a missing or emptied root as "user deleted everything".
    if !root.local.is_dir() {
        // First sync of a new root: create it. Later: a vanished root is a
        // guard stop, never "the user deleted everything".
        if bases.is_empty() && !root.local.exists() {
            std::fs::create_dir_all(&root.local)?;
        } else {
            return Err(DavError::Stopped(format!(
                "local folder {} is missing",
                root.local.display()
            )));
        }
    }
    let (local_list, skipped) = scan_local(&root.local)?;
    if local_list.is_empty() && base_files > EMPTY_ROOT_GUARD {
        return Err(DavError::Stopped(format!(
            "local folder is empty but {base_files} files were synced from it (unmounted?)"
        )));
    }
    let remote_root = root.remote.trim_matches('/');
    let remote_list = match dav.stat(remote_root).await? {
        Some(e) if e.is_dir => dav.list(remote_root, Depth::Infinity).await?,
        Some(_) => {
            return Err(DavError::Stopped(
                "the remote path is a file, not a folder".into(),
            ));
        }
        None if bases.is_empty() => {
            dav.mkcol(remote_root).await?;
            Vec::new()
        }
        None => {
            return Err(DavError::Stopped("the remote folder is gone".into()));
        }
    };
    let rel = |p: &str| -> Option<String> {
        let p = p.trim_matches('/');
        if remote_root.is_empty() {
            (!p.is_empty()).then(|| p.to_owned())
        } else {
            p.strip_prefix(remote_root)?
                .strip_prefix('/')
                .map(str::to_owned)
        }
    };
    let remote_entries: Vec<Entry> = remote_list
        .into_iter()
        .filter_map(|mut e| {
            let r = rel(&e.path)?;
            let name = r.rsplit('/').next().unwrap_or(&r);
            if ignored(name) {
                return None;
            }
            e.path = r;
            Some(e)
        })
        .collect();
    if remote_entries.is_empty() && base_files > EMPTY_ROOT_GUARD {
        return Err(DavError::Stopped(format!(
            "the hub folder is empty but {base_files} files were synced (refusing to delete them locally)"
        )));
    }

    for (path, why) in skipped {
        report.unsyncable += 1;
        let _ = store.mark_file(
            &root.id,
            &key(&path),
            &path,
            "unsyncable",
            why,
            opts.now + RETRY_UNSYNCABLE,
        );
    }

    // Key maps; same-key collisions (case or NFC/NFD twins) are reported, first wins (B5).
    let mut locals: HashMap<String, LocalEntry> = HashMap::new();
    for l in local_list {
        let k = key(&l.path);
        if let Some(first) = locals.get(&k) {
            report.unsyncable += 1;
            let why = format!("differs only by letter case from {}", first.path);
            let _ = store.mark_file(
                &root.id,
                &format!("{k}#{}", l.path),
                &l.path,
                "unsyncable",
                &why,
                opts.now + RETRY_UNSYNCABLE,
            );
            continue;
        }
        locals.insert(k, l);
    }
    let mut remotes: HashMap<String, Entry> = HashMap::new();
    for r in remote_entries {
        let k = key(&r.path);
        match remotes.get(&k) {
            // Prefer the spelling we synced before.
            Some(first)
                if bases.get(&k).is_some_and(|b| b.remote_path == r.path)
                    && first.path != r.path =>
            {
                remotes.insert(k, r);
            }
            Some(_) => report.unsyncable += 1,
            None => {
                remotes.insert(k, r);
            }
        }
    }

    // Skip paths in back-off (errors, unsyncable) until their retry time.
    let waiting: HashSet<String> = store
        .file_states(&root.id)
        .map_err(|e| DavError::Io(std::io::Error::other(e)))?
        .into_iter()
        .filter(|f| f.state != "synced" && f.retry_at > opts.now)
        .map(|f| f.key)
        .collect();

    // Hash only files whose size/mtime differ from the base.
    let mut hashes = HashMap::new();
    for (k, l) in &locals {
        if let (Some(b), Kind::File) = (bases.get(k), l.kind)
            && (b.local_size, b.local_mtime) != (l.size, l.mtime)
        {
            hashes.insert(k.clone(), hash_async(&l.os).await?);
        }
    }

    let (mut planned, held) = plan(&bases, &locals, &remotes, &hashes, opts.confirm_deletes);
    report.held_deletes = held;
    planned.retain(|p| !waiting.contains(&p.key));

    // Order (B4): renames/conflicts, folders top-down, transfers, deletes bottom-up.
    let rank = |a: Action| match a {
        Action::TypeConflict => 0,
        Action::MkdirLocal | Action::MkdirRemote => 1,
        Action::Download
        | Action::DownloadCompare
        | Action::Upload { .. }
        | Action::Nothing
        | Action::DropBase => 2,
        _ => 3,
    };
    planned.sort_by(|a, b| {
        let (ra, rb) = (rank(a.action), rank(b.action));
        ra.cmp(&rb).then_with(|| {
            if ra == 3 {
                depth(&b.key).cmp(&depth(&a.key))
            } else {
                depth(&a.key).cmp(&depth(&b.key))
            }
        })
    });

    let mut taken: HashSet<String> = locals.keys().chain(remotes.keys()).cloned().collect();
    for p in planned {
        match act(dav, store, root, opts, &p, &hashes, &mut taken, report).await {
            Ok(()) => {}
            // The session or the network is gone: stop, everything resumes next pass.
            Err(
                e @ DavError::Api(ApiError::Auth(_) | ApiError::Connect(_) | ApiError::Network(_)),
            ) => return Err(e),
            Err(e) => {
                let path = p
                    .local
                    .as_ref()
                    .map(|l| l.path.clone())
                    .or(p.remote.as_ref().map(|r| r.path.clone()))
                    .unwrap_or(p.key.clone());
                let (state, retry) = match &e {
                    // e.g. the web server refusing dotfiles (API-ASSUMPTIONS §10a).
                    DavError::Status { status: 403, .. } => ("unsyncable", RETRY_UNSYNCABLE),
                    _ => ("error", RETRY_ERROR),
                };
                if state == "unsyncable" {
                    report.unsyncable += 1;
                } else {
                    report.errors += 1;
                }
                let _ = store.mark_file(
                    &root.id,
                    &p.key,
                    &path,
                    state,
                    &e.to_string(),
                    opts.now + retry,
                );
            }
        }
    }
    Ok(())
}

fn remote_path_for(root: &Root, local_rel: &str) -> String {
    let r = root.remote.trim_matches('/');
    if r.is_empty() {
        local_rel.to_owned()
    } else {
        format!("{r}/{local_rel}")
    }
}

fn local_path_for(root: &Root, rel: &str) -> PathBuf {
    join_rel(&root.local, rel)
}

/// `base` + a `/`-separated relative path, segment by segment.
fn join_rel(base: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(base.to_path_buf(), |p, seg| p.join(seg))
}

fn store_err(e: solidified_store::Error) -> DavError {
    DavError::Io(std::io::Error::other(e))
}

#[allow(clippy::too_many_arguments)]
async fn act<A: AuthProvider>(
    dav: &Dav<A>,
    store: &Store,
    root: &Root,
    opts: Options,
    p: &Planned,
    hashes: &HashMap<String, String>,
    taken: &mut HashSet<String>,
    report: &mut Report,
) -> Result<(), DavError> {
    let put = |f: &FileState| store.put_file_state(&root.id, f).map_err(store_err);
    let drop = || store.drop_file_state(&root.id, &p.key).map_err(store_err);
    match p.action {
        Action::Nothing => {
            // Keep the base fresh: a touched file (same hash), or a folder/file
            // present on both sides with no base yet.
            if let (Some(l), Some(r)) = (&p.local, &p.remote) {
                let mut f = p.base.clone().unwrap_or_else(|| FileState {
                    key: p.key.clone(),
                    state: "synced".into(),
                    ..Default::default()
                });
                if p.base.is_none() && l.kind == Kind::File {
                    return Ok(()); // New/New files go through DownloadCompare, never here
                }
                let fresh = (f.local_size, f.local_mtime) != (l.size, l.mtime) || p.base.is_none();
                if fresh {
                    f.path = l.path.clone();
                    f.remote_path = r.path.clone();
                    f.is_dir = l.kind == Kind::Dir;
                    f.local_size = l.size;
                    f.local_mtime = l.mtime;
                    if let Some(h) = hashes.get(&p.key) {
                        f.local_hash = h.clone();
                    }
                    put(&f)?;
                }
            }
        }
        Action::DropBase => drop()?,
        Action::MkdirRemote => {
            let l = p.local.as_ref().expect("local dir");
            let rp = remote_path_for(root, &l.path);
            dav.mkcol(&rp).await?;
            put(&FileState {
                key: p.key.clone(),
                path: l.path.clone(),
                remote_path: rp_rel(root, &rp),
                is_dir: true,
                state: "synced".into(),
                ..Default::default()
            })?;
            report.dirs += 1;
        }
        Action::MkdirLocal => {
            let r = p
                .remote
                .as_ref()
                .map(|r| r.path.clone())
                .or(p.base.as_ref().map(|b| b.remote_path.clone()))
                .expect("remote dir");
            let local_rel = nfc(&r);
            check_local_names(&local_rel)?;
            std::fs::create_dir_all(local_path_for(root, &local_rel))?;
            put(&FileState {
                key: p.key.clone(),
                path: local_rel,
                remote_path: r,
                is_dir: true,
                state: "synced".into(),
                ..Default::default()
            })?;
            report.dirs += 1;
        }
        Action::Download => {
            let r = p.remote.as_ref().expect("remote file");
            let local_rel = p
                .local
                .as_ref()
                .map(|l| l.path.clone())
                .unwrap_or_else(|| nfc(&r.path));
            check_local_names(&local_rel)?;
            let target = local_path_for(root, &local_rel);
            let tmp = download_tmp(dav, root, r, &target).await?;
            // Changed locally while downloading? Leave it for the next pass.
            if let Some(l) = &p.local {
                let m = std::fs::metadata(&l.os)?;
                if (m.len(), mtime_of(&m)) != (l.size, l.mtime) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(DavError::Stopped(
                        "changed locally during the download".into(),
                    ));
                }
            }
            let hash = hash_async(&tmp).await?;
            std::fs::rename(&tmp, &target)?;
            put(&synced(&p.key, &local_rel, &target, &hash, r)?)?;
            report.downloaded += 1;
        }
        Action::DownloadCompare => {
            let r = p.remote.as_ref().expect("remote file");
            let l = p.local.as_ref().expect("local file");
            let tmp = download_tmp(dav, root, r, &l.os).await?;
            let theirs = hash_async(&tmp).await?;
            let ours = match hashes.get(&p.key) {
                Some(h) => h.clone(),
                None => hash_async(&l.os).await?,
            };
            if theirs == ours {
                std::fs::remove_file(&tmp)?;
                put(&synced(&p.key, &l.path, &l.os, &ours, r)?)?;
                return Ok(());
            }
            // Conflict (B7): remote keeps the path, ours becomes a conflict copy.
            let copy_rel = conflict_path(&l.path, &root.host, &date(opts.now), taken);
            taken.insert(key(&copy_rel));
            let copy = local_path_for(root, &copy_rel);
            std::fs::rename(&l.os, &copy)?;
            std::fs::rename(&tmp, &l.os)?;
            put(&synced(&p.key, &l.path, &l.os, &theirs, r)?)?;
            let copy_remote = remote_path_for(root, &copy_rel);
            dav.put_file(&copy_remote, &copy, true).await?;
            let e = dav.stat(&copy_remote).await?.ok_or(DavError::NotFound)?;
            put(&synced(
                &key(&copy_rel),
                &copy_rel,
                &copy,
                &ours,
                &Entry {
                    path: rp_rel(root, &copy_remote),
                    ..e
                },
            )?)?;
            report.conflicts += 1;
        }
        Action::Upload { create_only } => {
            let l = p.local.as_ref().expect("local file");
            let rp = p
                .remote
                .as_ref()
                .map(|r| remote_path_for(root, &r.path))
                .unwrap_or_else(|| remote_path_for(root, &l.path));
            // Preflight (B6): the remote must still be the version we last saw.
            if !create_only {
                let b = p.base.as_ref().expect("base for an update");
                if let Some(now) = dav.stat(&rp).await?
                    && (now.size, now.mtime.unwrap_or(0)) != (b.remote_size, b.remote_mtime)
                {
                    let mut again = p.clone();
                    again.remote = Some(Entry {
                        path: rp_rel(root, &rp),
                        ..now
                    });
                    again.action = Action::DownloadCompare;
                    return Box::pin(act(dav, store, root, opts, &again, hashes, taken, report))
                        .await;
                }
            }
            match dav.put_file(&rp, &l.os, create_only).await {
                Err(DavError::Precondition) => {
                    // Appeared meanwhile: compare instead of overwriting (#10 → #12).
                    let now = dav.stat(&rp).await?.ok_or(DavError::NotFound)?;
                    let mut again = p.clone();
                    again.remote = Some(Entry {
                        path: rp_rel(root, &rp),
                        ..now
                    });
                    again.action = Action::DownloadCompare;
                    return Box::pin(act(dav, store, root, opts, &again, hashes, taken, report))
                        .await;
                }
                r => r?,
            }
            let e = dav.stat(&rp).await?.ok_or(DavError::NotFound)?;
            let hash = match hashes.get(&p.key) {
                Some(h) => h.clone(),
                None => hash_async(&l.os).await?,
            };
            let mut f = synced(
                &p.key,
                &l.path,
                &l.os,
                &hash,
                &Entry {
                    path: rp_rel(root, &rp),
                    ..e
                },
            )?;
            // The upload's own local stat, not a later one: an edit during the
            // upload then shows up as a change next pass.
            f.local_size = l.size;
            f.local_mtime = l.mtime;
            put(&f)?;
            report.uploaded += 1;
        }
        Action::DeleteRemote => {
            let b = p.base.as_ref().expect("base");
            dav.delete(&remote_path_for(root, &b.remote_path), false)
                .await?;
            drop()?;
            report.remote_deleted += 1;
        }
        Action::RmdirRemote => {
            let b = p.base.as_ref().expect("base");
            dav.delete(&remote_path_for(root, &b.remote_path), true)
                .await?;
            drop()?;
            report.remote_deleted += 1;
        }
        Action::TrashLocal | Action::RmdirLocal => {
            let l = p.local.as_ref().expect("local entry");
            // Folders: their synced files went to the trash first (bottom-up);
            // what's left is ignored junk, so an empty folder is removed and a
            // non-empty one moved to the trash as a whole.
            if l.kind == Kind::Dir && std::fs::remove_dir(&l.os).is_ok() {
                drop()?;
                return Ok(());
            }
            let dest = unique(&join_rel(&root.trash.join(date(opts.now)), &l.path));
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            move_path(&l.os, &dest)?;
            drop()?;
            report.trashed += 1;
        }
        Action::TypeConflict => {
            // File here, folder there (or the reverse): our entry steps aside
            // under a conflict name; the next pass syncs both.
            let l = p.local.as_ref().expect("local entry");
            let copy_rel = conflict_path(&l.path, &root.host, &date(opts.now), taken);
            taken.insert(key(&copy_rel));
            std::fs::rename(&l.os, local_path_for(root, &copy_rel))?;
            drop()?;
            report.conflicts += 1;
        }
    }
    Ok(())
}

/// Remote path relative to the root (what file_state stores).
fn rp_rel(root: &Root, rp: &str) -> String {
    let r = root.remote.trim_matches('/');
    if r.is_empty() {
        rp.to_owned()
    } else {
        rp.strip_prefix(r)
            .map(|x| x.trim_start_matches('/').to_owned())
            .unwrap_or_else(|| rp.to_owned())
    }
}

fn check_local_names(rel: &str) -> Result<(), DavError> {
    for seg in rel.split('/') {
        if let Some(why) = local_name_problem(seg) {
            return Err(DavError::Status {
                status: 403,
                message: format!("{seg}: {why}"),
            });
        }
    }
    Ok(())
}

/// Downloads `r` next to `target` into `.solidified-part-<hash>`, checks the length,
/// fsyncs, and returns the temp path (B6). The caller renames it into place.
/// ponytail: no resume across passes; a failed download restarts next pass.
async fn download_tmp<A: AuthProvider>(
    dav: &Dav<A>,
    root: &Root,
    r: &Entry,
    target: &Path,
) -> Result<PathBuf, DavError> {
    let dir = target.parent().unwrap_or(&root.local);
    std::fs::create_dir_all(dir)?;
    let mut h = DefaultHasher::new();
    r.path.hash(&mut h);
    let tmp = dir.join(format!(".solidified-part-{:016x}", h.finish()));
    let mut f = tokio::fs::File::create(&tmp).await?;
    let got = dav.get_to(&remote_path_for(root, &r.path), 0, &mut f).await;
    let got = match got {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    f.sync_all().await?;
    if got != r.size {
        let _ = std::fs::remove_file(&tmp);
        return Err(DavError::Stopped(format!(
            "short download: {got} of {} bytes",
            r.size
        )));
    }
    Ok(tmp)
}

/// A base row for a file now identical on both sides.
fn synced(
    k: &str,
    local_rel: &str,
    local: &Path,
    hash: &str,
    r: &Entry,
) -> Result<FileState, DavError> {
    let m = std::fs::metadata(local)?;
    Ok(FileState {
        key: k.to_owned(),
        path: local_rel.to_owned(),
        remote_path: r.path.clone(),
        is_dir: false,
        remote_id: r.etag.clone().unwrap_or_default(),
        remote_size: r.size,
        remote_mtime: r.mtime.unwrap_or(0),
        local_size: m.len(),
        local_mtime: mtime_of(&m),
        local_hash: hash.to_owned(),
        state: "synced".into(),
        error: String::new(),
        retry_at: 0,
    })
}

/// Rename, or copy + remove across filesystems (the trash may be elsewhere).
fn move_path(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if from.is_dir() {
        copy_dir(from, to)?;
        std::fs::remove_dir_all(from)
    } else {
        std::fs::copy(from, to)?;
        std::fs::File::open(to)?.sync_all()?;
        std::fs::remove_file(from)
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(k: &str, dir: bool) -> FileState {
        FileState {
            key: k.into(),
            path: k.into(),
            remote_path: k.into(),
            is_dir: dir,
            remote_size: 1,
            remote_mtime: 10,
            local_size: 1,
            local_mtime: 10,
            local_hash: "h".into(),
            state: "synced".into(),
            ..Default::default()
        }
    }
    fn local(k: &str, dir: bool) -> LocalEntry {
        LocalEntry {
            path: k.into(),
            os: PathBuf::from(k),
            kind: if dir { Kind::Dir } else { Kind::File },
            size: 1,
            mtime: 10,
        }
    }
    fn remote(k: &str, dir: bool, mtime: i64) -> Entry {
        Entry {
            path: k.into(),
            is_dir: dir,
            size: 1,
            mtime: Some(mtime),
            ..Default::default()
        }
    }
    fn map<T>(items: Vec<(&str, T)>) -> HashMap<String, T> {
        items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
    }
    fn action(plan: &[Planned], k: &str) -> Action {
        plan.iter().find(|p| p.key == k).unwrap().action
    }

    #[test]
    fn folder_deleted_locally_but_changed_remotely_is_restored() {
        let bases = map(vec![("d", base("d", true)), ("d/a", base("d/a", false))]);
        let remotes = map(vec![
            ("d", remote("d", true, 10)),
            ("d/a", remote("d/a", false, 99)),
        ]);
        let (plan, held) = plan(&bases, &HashMap::new(), &remotes, &HashMap::new(), false);
        assert_eq!(held, 0);
        assert_eq!(
            action(&plan, "d/a"),
            Action::Download,
            "#6 keep the changed copy"
        );
        assert_eq!(
            action(&plan, "d"),
            Action::MkdirLocal,
            "the folder comes back for it"
        );
    }

    #[test]
    fn folder_deleted_remotely_but_new_file_locally_is_restored() {
        let bases = map(vec![("d", base("d", true))]);
        let locals = map(vec![
            ("d", local("d", true)),
            ("d/new", local("d/new", false)),
        ]);
        let (plan, _) = plan(&bases, &locals, &HashMap::new(), &HashMap::new(), false);
        assert_eq!(action(&plan, "d/new"), Action::Upload { create_only: true });
        assert_eq!(action(&plan, "d"), Action::MkdirRemote);
    }

    #[test]
    fn mass_delete_guard_holds_deletes_until_confirmed() {
        let keys: Vec<String> = (0..20).map(|i| format!("f{i}")).collect();
        let bases: HashMap<String, FileState> =
            keys.iter().map(|k| (k.clone(), base(k, false))).collect();
        let locals: HashMap<String, LocalEntry> =
            keys.iter().map(|k| (k.clone(), local(k, false))).collect();
        // 10 of 20 deleted on the hub: 50% > 20% and > 5 → held.
        let remotes: HashMap<String, Entry> = keys
            .iter()
            .take(10)
            .map(|k| (k.clone(), remote(k, false, 10)))
            .collect();
        let (p, held) = plan(&bases, &locals, &remotes, &HashMap::new(), false);
        assert_eq!(held, 10);
        assert!(p.iter().all(|x| x.action == Action::Nothing));
        let (p, held) = plan(&bases, &locals, &remotes, &HashMap::new(), true);
        assert_eq!(held, 0);
        assert_eq!(
            p.iter().filter(|x| x.action == Action::TrashLocal).count(),
            10
        );
        // A few deletes in a big tree pass: 3 of 20.
        let remotes: HashMap<String, Entry> = keys
            .iter()
            .skip(3)
            .map(|k| (k.clone(), remote(k, false, 10)))
            .collect();
        assert_eq!(plan(&bases, &locals, &remotes, &HashMap::new(), false).1, 0);
    }

    #[test]
    fn names_and_dates() {
        let taken: HashSet<String> = ["docs/report (conflict my-laptop 2026-11-23).txt"]
            .iter()
            .map(|s| key(s))
            .collect();
        assert_eq!(
            conflict_path("docs/report.txt", "my laptop", "2026-11-23", &taken),
            "docs/report (conflict my-laptop 2026-11-23 2).txt"
        );
        assert_eq!(
            conflict_path("Makefile", "h", "2026-01-01", &HashSet::new()),
            "Makefile (conflict h 2026-01-01)"
        );
        assert_eq!(
            conflict_path(".bashrc", "h", "2026-01-01", &HashSet::new()),
            ".bashrc (conflict h 2026-01-01)"
        );
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_795_367_168), "2026-11-22");
        assert_eq!(date(1_835_438_400), "2028-02-29");
        assert!(
            ignored(".solidified-part-abc")
                && ignored(".DS_Store")
                && ignored("x.swp")
                && !ignored("notes.txt")
        );
        assert!(local_name_problem(&"x".repeat(300)).is_some());
    }

    #[test]
    fn local_scan_reports_symlinks_and_skips_ignored() {
        let dir = std::env::temp_dir().join(format!("solidified-tui-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("sub/b.txt"), "bb").unwrap();
        std::fs::write(dir.join(".DS_Store"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("a.txt"), dir.join("link")).unwrap();
        let (mut es, skipped) = scan_local(&dir).unwrap();
        es.sort_by(|a, b| a.path.cmp(&b.path));
        let paths: Vec<_> = es
            .iter()
            .map(|e| (e.path.as_str(), e.kind, e.size))
            .collect();
        assert_eq!(
            paths,
            [
                ("a.txt", Kind::File, 1),
                ("sub", Kind::Dir, 0),
                ("sub/b.txt", Kind::File, 2)
            ]
        );
        #[cfg(unix)]
        assert_eq!(
            skipped,
            [("link".to_owned(), "symbolic links are not synced")]
        );
        assert_eq!(
            hash_file(&dir.join("a.txt")).unwrap(),
            blake3::hash(b"a").to_hex().to_string()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
