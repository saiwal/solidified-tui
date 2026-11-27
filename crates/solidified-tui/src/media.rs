//! Image cache (handoff §11): the daemon downloads images of recent posts into
//! `<data>/media/`; the TUI only reads from there (no network on render paths).

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use solidified_api::{AuthProvider, Client};
use solidified_render::{MediaKind, media_urls};
use solidified_store::{Account, Store};
use tracing::{info, warn};

/// Total cache size; least recently used files go first.
pub const CACHE_MAX: u64 = 100 << 20;
/// Largest single download.
pub const FILE_MAX: u64 = 5 << 20;
/// Posts whose images are prefetched, newest first.
const RECENT_POSTS: u32 = 30;
/// Downloads per daemon cycle, so one cycle never stalls on a gallery.
pub const PER_CYCLE: usize = 10;
/// Downloads per one-shot `solidified-tui sync` (the user is waiting for exactly this).
pub const PER_SYNC: usize = 40;
/// A failed URL is retried after this long.
const RETRY_FAILED: Duration = Duration::from_secs(24 * 3600);

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("media")
}

/// Cache file for an image URL (as written in the post).
/// ponytail: std's DefaultHasher; a toolchain upgrade may change it, which only
/// costs re-downloads. Switch to a pinned hash if that ever matters.
pub fn path_for(dir: &Path, url: &str) -> PathBuf {
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    dir.join(format!("{:016x}.img", h.finish()))
}

fn fail_marker(p: &Path) -> PathBuf {
    p.with_extension("fail")
}

/// The URL to download for an image, preferring a small server-side version:
///
/// - Hubzilla stores photos in scales (`/photo/<id>-0` original, `-1` 1024px,
///   `-2` 640px, `-3` 320px); for our own hub's photos, fetch 640px.
/// - Lemmy and friends serve images through pict-rs, which resizes on request
///   with `?thumbnail=<px>`.
///
/// 640px is plenty for a terminal and keeps downloads and decoding small (a
/// 12-megapixel original would exceed the TUI's decode limit and not show).
pub fn fetch_url(url: &str, hub: &str) -> String {
    if url.contains("/pictrs/image/") && !url.contains('?') {
        return format!("{url}?thumbnail=640");
    }
    let Some(rest) = url
        .strip_prefix(hub)
        .and_then(|r| r.strip_prefix("/photo/"))
    else {
        return url.to_owned();
    };
    let (name, ext) = match rest.rsplit_once('.') {
        Some((n, e)) => (n, format!(".{e}")),
        None => (rest, String::new()),
    };
    match name.rsplit_once('-') {
        Some((id, "0" | "1")) if !id.is_empty() && !id.contains('/') => {
            format!("{hub}/photo/{id}-2{ext}")
        }
        _ => url.to_owned(),
    }
}

/// Result of one prefetch pass.
#[derive(Debug, Default, Clone, Copy)]
pub struct Prefetched {
    pub fetched: usize,
    pub failed: usize,
}

/// Downloads up to `limit` missing images: widget pictures, then the authors
/// of recent posts and their comments, then the posts' own images.
pub async fn prefetch<A: AuthProvider>(
    store: &Store,
    client: &Client<A>,
    acct: &Account,
    dir: &Path,
    limit: usize,
) -> Prefetched {
    let posts = match store.stream(acct, "network", RECENT_POSTS, 0) {
        Ok(p) => p,
        Err(e) => {
            warn!("media prefetch: {e}");
            return Prefetched::default();
        }
    };
    let mut items = posts.clone();
    for p in &posts {
        items.extend(store.thread(acct, &p.mid).unwrap_or_default());
    }
    // The public stream's authors, once it has been shown.
    items.extend(store.stream(acct, "pubstream", 20, 0).unwrap_or_default());
    let urls: Vec<String> = widget_urls(store, acct)
        .into_iter()
        .chain(items.iter().filter_map(|i| author_photo(&i.raw_json)))
        .chain(
            posts
                .iter()
                .flat_map(|p| media_urls(&p.body, &p.mimetype))
                .filter(|(k, _)| *k == MediaKind::Image)
                .map(|(_, u)| u),
        )
        .collect();
    fetch_all(client, acct, dir, urls, limit).await
}

/// Photos per album fetch: the 640 px copies (`imgscale` 2, ~100 KB each)
/// the photos page shows, newest first.
pub const PHOTOS_PER_FETCH: usize = 40;

/// The pictures of fetched photo docs (`photos`: album covers, `album:…`:
/// its photos), right after the daemon fetched them.
pub async fn prefetch_photos<A: AuthProvider>(
    store: &Store,
    client: &Client<A>,
    acct: &Account,
    dir: &Path,
    docs: &[String],
) -> Prefetched {
    let mut urls = Vec::new();
    for d in docs
        .iter()
        .filter(|d| *d == "photos" || d.starts_with("album:"))
    {
        let v: serde_json::Value = store
            .doc(acct, &format!("w:{d}"))
            .ok()
            .flatten()
            .and_then(|(v, _)| serde_json::from_str(&v).ok())
            .unwrap_or_default();
        for p in v.as_array().map(Vec::as_slice).unwrap_or_default() {
            for k in ["thumb", "src"] {
                if let Some(u) = p[k].as_str().filter(|u| !u.is_empty()) {
                    urls.push(u.to_owned());
                }
            }
        }
    }
    if urls.is_empty() {
        return Prefetched::default();
    }
    fetch_all(client, acct, dir, urls, PHOTOS_PER_FETCH).await
}

/// The authors' pictures of one thread (opened in the TUI, maybe older than
/// what `prefetch` covers).
pub async fn prefetch_thread<A: AuthProvider>(
    store: &Store,
    client: &Client<A>,
    acct: &Account,
    dir: &Path,
    top: &solidified_store::ItemRow,
) -> Prefetched {
    let urls: Vec<String> = std::iter::once(top.clone())
        .chain(store.thread(acct, &top.mid).unwrap_or_default())
        .filter_map(|i| author_photo(&i.raw_json))
        .collect();
    fetch_all(client, acct, dir, urls, PER_CYCLE).await
}

/// An item's author picture (`author.photo.src` in the hub's item JSON).
pub fn author_photo(raw_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    v["author"]["photo"]["src"].as_str().map(str::to_owned)
}

/// Downloads the web URLs among `urls` that aren't cached (or recently
/// failed), at most `limit`, each once.
async fn fetch_all<A: AuthProvider>(
    client: &Client<A>,
    acct: &Account,
    dir: &Path,
    urls: Vec<String>,
    limit: usize,
) -> Prefetched {
    let mut done = Prefetched::default();
    if let Err(e) = std::fs::create_dir_all(dir) {
        warn!("media cache {}: {e}", dir.display());
        return done;
    }
    let mut seen = std::collections::HashSet::new();
    for url in urls {
        if done.fetched >= limit {
            break;
        }
        if !(url.starts_with("https://") || url.starts_with("http://")) || !seen.insert(url.clone())
        {
            continue;
        }
        let path = path_for(dir, &url);
        if path.exists() || recently_failed(&fail_marker(&path)) {
            continue;
        }
        match download(client, &fetch_url(&url, &acct.hub), &path).await {
            Ok(()) => done.fetched += 1,
            Err(e) => {
                done.failed += 1;
                // Not logging the URL's query part: it can carry tokens.
                warn!(url = %url.split('?').next().unwrap_or(""), "image not cached: {e}");
                let _ = std::fs::write(fail_marker(&path), e.as_bytes());
            }
        }
    }
    if done.fetched > 0 {
        info!(account = %acct.channel, fetched = done.fetched, "images cached");
        prune(dir, CACHE_MAX);
    }
    done
}

/// Avatars and covers the widgets show (`tui::widgets` `Pic`): notification
/// and connection photos, and the picture fields of cached widget documents.
fn widget_urls(store: &Store, acct: &Account) -> Vec<String> {
    let mut urls: Vec<String> = store
        .notifications(acct, 8)
        .unwrap_or_default()
        .into_iter()
        .map(|n| n.photo)
        .chain(
            store
                .connections(acct)
                .unwrap_or_default()
                .into_iter()
                .take(16)
                .map(|c| c.photo),
        )
        .collect();
    for doc in [
        "w:profile",
        "w:popular",
        "w:birthdays",
        "w:directory",
        "w:dir_suggest",
    ] {
        if let Some((v, _)) = store.doc(acct, doc).ok().flatten() {
            picture_fields(&serde_json::from_str(&v).unwrap_or_default(), &mut urls);
        }
    }
    urls.dedup();
    urls
}

/// Keys whose string values are pictures, in `Handlers/Profile.php`,
/// `StreamWidgets.php` (popular), `Connections.php` (birthdays) and
/// `Directory.php` (`photo`).
const PICTURE_KEYS: [&str; 4] = ["channel_photo_l", "channel_cover", "authorAvatar", "photo"];

fn picture_fields(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m {
                match x.as_str() {
                    Some(s) if PICTURE_KEYS.contains(&k.as_str()) && !s.is_empty() => {
                        out.push(s.to_owned())
                    }
                    _ => picture_fields(x, out),
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| picture_fields(x, out)),
        _ => {}
    }
}

fn recently_failed(marker: &Path) -> bool {
    marker
        .metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().unwrap_or_default() < RETRY_FAILED)
}

/// Streams to a temp file in the same directory, then renames: a reader never
/// sees a partial image.
async fn download<A: AuthProvider>(
    client: &Client<A>,
    url: &str,
    path: &Path,
) -> Result<(), String> {
    let tmp = path.with_extension("part");
    let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let r = client
        .fetch_media(url, FILE_MAX, |b| file.write_all(b))
        .await;
    let r = r.map_err(|e| e.to_string()).and_then(|_| {
        file.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    });
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Deletes the least recently used cached images until the total fits `max`.
/// The TUI bumps a file's mtime when it shows it.
pub fn prune(dir: &Path, max: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "img"))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort();
    for (_, len, p) in files {
        if total <= max {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total -= len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_photos_use_the_640px_scale() {
        let hub = "https://hub.example";
        assert_eq!(
            fetch_url("https://hub.example/photo/abc123-0.jpg", hub),
            "https://hub.example/photo/abc123-2.jpg"
        );
        assert_eq!(
            fetch_url("https://hub.example/photo/abc123-1.png", hub),
            "https://hub.example/photo/abc123-2.png"
        );
        assert_eq!(
            fetch_url("https://lemmy.world/pictrs/image/abc.jpeg", hub),
            "https://lemmy.world/pictrs/image/abc.jpeg?thumbnail=640"
        );
        let q = "https://lemmy.world/pictrs/image/abc.jpeg?format=webp";
        assert_eq!(fetch_url(q, hub), q);
        // Already small, profile photos, other hosts: unchanged.
        for u in [
            "https://hub.example/photo/abc123-3.jpg",
            "https://hub.example/photo/profile/m/53",
            "https://other.example/photo/abc123-0.jpg",
            "https://hub.example/images/x-0.png",
        ] {
            assert_eq!(fetch_url(u, hub), u);
        }
    }

    #[test]
    fn picture_fields_are_found_anywhere() {
        let v = serde_json::json!({"channel_name": "x", "channel_photo_l": "https://h/p/l",
            "channel_cover": "", "popular": [{"authorAvatar": "https://h/a", "title": "t"}]});
        let mut out = Vec::new();
        picture_fields(&v, &mut out);
        out.sort();
        assert_eq!(out, ["https://h/a", "https://h/p/l"]);
    }

    #[test]
    fn prune_keeps_the_most_recent() {
        let dir = std::env::temp_dir().join(format!("solidified-tui-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        for (i, name) in ["old", "mid", "new"].iter().enumerate() {
            let p = dir.join(format!("{name}.img"));
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - Duration::from_secs(100 * (3 - i as u64)))
                .unwrap();
        }
        std::fs::write(dir.join("x.fail"), "e").unwrap();
        prune(&dir, 200);
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["mid.img", "new.img", "x.fail"]);
        assert_eq!(
            path_for(&dir, "https://a/b.png"),
            path_for(&dir, "https://a/b.png")
        );
        assert_ne!(
            path_for(&dir, "https://a/b.png"),
            path_for(&dir, "https://a/c.png")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
