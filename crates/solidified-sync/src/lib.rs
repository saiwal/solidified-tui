//! Content pull/push engine and notification sources (SYNC-DESIGN Part A).

mod flush;
pub mod live;
mod transport;

pub use flush::{FlushReport, UNKNOWN_DELAY, flush_outbox};

use solidified_store::{DRAFT_TYPES, DraftRow};
pub use transport::{
    POLL_IDLE, POLL_LIVE, POLL_WATCHED, PollingTransport, Transport, store_notifications,
};

use solidified_api::{ApiError, AuthProvider, Client, Item, Order};
use solidified_store::{
    Account, ChatMessageRow, ChatRoomRow, ConnectionRow, ItemRow, OutboxKind, Store,
};

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error("local database: {0}")]
    Store(#[from] solidified_store::Error),
}

/// Pages fetched per pull at most (SYNC-DESIGN A1).
pub const MAX_PAGES: u32 = 3;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PullReport {
    pub pages: u32,
    pub fetched: usize,
    pub changed: usize,
    /// Threads whose comments were refreshed.
    pub threads: usize,
}

/// Changed threads whose comments are fetched per pull, newest activity first.
pub const THREADS_PER_PULL: usize = 10;

/// Pulls the network stream by last activity, stopping at the first page with
/// no changes or after `MAX_PAGES` (SYNC-DESIGN A1).
///
/// Not yet done here: the suspect-deletion check and comment fetches.
pub async fn pull_network<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
) -> Result<PullReport, SyncError> {
    pull_stream(client, store, acct, "network").await
}

/// Same as `pull_network`, for the direct-message stream (`dm=1`), stored as
/// stream `"direct"`.
pub async fn pull_direct<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
) -> Result<PullReport, SyncError> {
    pull_stream(client, store, acct, "direct").await
}

/// Same as `pull_network`, for our own channel's wall (`/spa/channel/:nick`,
/// pinned posts first), stored as stream `"channel"`.
pub async fn pull_channel<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
) -> Result<PullReport, SyncError> {
    pull_stream(client, store, acct, "channel").await
}

async fn pull_stream<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    stream: &str,
) -> Result<PullReport, SyncError> {
    let mut report = PullReport::default();
    let mut start = 0;
    while report.pages < MAX_PAGES {
        let page = match stream {
            "direct" => client.direct(start, Order::Commented).await?,
            "channel" => {
                client
                    .channel(&acct.channel, start, Order::Commented)
                    .await?
            }
            "pubstream" => client.pubstream(start).await?,
            _ => client.network(start, Order::Commented).await?,
        };
        report.pages += 1;
        report.fetched += page.items.len();
        let rows: Vec<ItemRow> = page.items.iter().map(item_row).collect();
        let changed = store.upsert_stream_changed(acct, stream, &rows)?;
        // The first page (by last activity) is complete for activity after its
        // oldest entry: what we cache there and it lacks has left the stream.
        // Pinned posts lead the wall whatever their age, so they don't count.
        // The public stream is ordered by creation, so it's left alone.
        // An empty page prunes nothing (an empty answer is more likely a
        // glitch than a stream emptied on the hub).
        if start == 0 && stream != "pubstream" && !page.items.is_empty() {
            let listed: Vec<String> = page.items.iter().map(|i| i.uuid.clone()).collect();
            let oldest = page
                .items
                .iter()
                .filter(|i| !i.flags.iter().any(|f| f == "pinned"))
                .map(|i| i.commented.as_str())
                .min();
            match (page.meta.has_more, oldest) {
                (false, _) => {
                    store.prune_stream(acct, stream, &listed, None)?;
                }
                (true, Some(oldest)) => {
                    store.prune_stream(acct, stream, &listed, Some(oldest))?;
                }
                (true, None) => {}
            }
        }
        report.changed += changed.len();
        // Comments of changed threads (SYNC-DESIGN A1), bounded per pull.
        for it in page
            .items
            .iter()
            .filter(|i| changed.contains(&i.uuid) && i.comment_count > 0)
        {
            if report.threads >= THREADS_PER_PULL {
                break;
            }
            pull_thread(client, store, acct, &it.uuid, &it.mid).await?;
            report.threads += 1;
        }
        if changed.is_empty() || !page.meta.has_more {
            break;
        }
        start = page.meta.offset + page.meta.root_count;
    }
    Ok(report)
}

/// Fetches a thread for the post window: its comments, and its top too
/// when `top` isn't cached (into the internal stream `"opened"`, which no view
/// lists: an article or card opened from its page). Articles and cards come
/// from their own routes, since the item routes refuse them and leave out
/// their comments (SERVER-GAPS G13). Returns the top.
pub async fn pull_any_thread<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    uuid: &str,
    top: Option<ItemRow>,
) -> Result<ItemRow, SyncError> {
    let collection = |t: &ItemRow| {
        serde_json::from_str::<serde_json::Value>(&t.raw_json)
            .ok()
            .and_then(|v| v["item_type"].as_i64())
            .is_some_and(|t| t == 6 || t == 7)
    };
    let top = match top {
        Some(t) if !collection(&t) => t,
        Some(_) => return pull_collection_thread(client, store, acct, uuid).await,
        None => match client.item(uuid).await {
            Ok(it) => {
                let row = item_row(&it);
                store.upsert_stream(acct, "opened", std::slice::from_ref(&row))?;
                row
            }
            Err(ApiError::Rejected { .. }) => {
                return pull_collection_thread(client, store, acct, uuid).await;
            }
            Err(e) => return Err(e.into()),
        },
    };
    pull_thread(client, store, acct, uuid, &top.mid).await?;
    Ok(top)
}

async fn pull_collection_thread<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    uuid: &str,
) -> Result<ItemRow, SyncError> {
    for plural in ["articles", "cards"] {
        match client.collection_thread(plural, &acct.channel, uuid).await {
            Ok((top, comments)) => {
                let row = item_row(&top);
                store.upsert_stream(acct, "opened", std::slice::from_ref(&row))?;
                let rows: Vec<ItemRow> = comments.iter().map(item_row).collect();
                store.replace_thread(acct, &row.mid, &rows)?;
                return Ok(row);
            }
            Err(ApiError::Rejected { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(ApiError::Invalid(format!("no post, article or card {uuid}")).into())
}

/// Fetches a thread's full comment list and stores it; comments missing from
/// it were deleted on the hub (SYNC-DESIGN A1). `root_mid` is the top's mid.
pub async fn pull_thread<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    root_uuid: &str,
    root_mid: &str,
) -> Result<usize, SyncError> {
    let comments = client.comments(root_uuid).await?;
    let rows: Vec<ItemRow> = comments.iter().map(item_row).collect();
    Ok(store.replace_thread(acct, root_mid, &rows)?)
}

pub(crate) fn item_row(it: &Item) -> ItemRow {
    ItemRow {
        uuid: it.uuid.clone(),
        mid: it.mid.clone(),
        parent_mid: it.parent_mid.clone(),
        thr_parent: it.thr_parent.clone(),
        created: it.created.clone(),
        edited: it.edited.clone(),
        commented: it.commented.clone(),
        title: it.title.clone(),
        body: it.body.clone(),
        mimetype: it.mimetype.clone(),
        author_name: it.author.name.clone(),
        author_addr: it.author.address.clone(),
        comment_count: it.comment_count,
        like_count: it.like_count,
        viewer_liked: it.viewer_liked,
        local_state: "synced".into(),
        flags: serde_json::to_string(&it.flags).unwrap_or_else(|_| "[]".into()),
        raw_json: it.raw.to_string(),
    }
}

/// One full sync of an account: send queued writes first (so a pull doesn't
/// overwrite them with stale server state), then pull.
pub async fn sync_account<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    now: i64,
) -> Result<(FlushReport, PullReport), SyncError> {
    let flushed = flush_outbox(client, store, acct, now).await?;
    let mut pulled = pull_network(client, store, acct).await?;
    pulled.changed += pull_drafts(client, store, acct).await?;
    for r in [
        pull_direct(client, store, acct).await?,
        pull_channel(client, store, acct).await?,
    ] {
        pulled.pages += r.pages;
        pulled.fetched += r.fetched;
        pulled.changed += r.changed;
        pulled.threads += r.threads;
    }
    let stale = store
        .connections_age(acct)?
        .is_none_or(|age| age > CONNECTIONS_EVERY);
    if flushed.connections_changed || stale {
        pull_connections(client, store, acct).await?;
    }
    if store
        .doc(acct, "nav")?
        .is_none_or(|(_, age)| age > HUB_DOCS_EVERY)
        || store.doc(acct, "features")?.is_none()
        // Cached by an older build, before it kept the frontend-module toggles.
        || store
            .doc(acct, "spa_prefs")?
            .is_none_or(|(v, _)| !v.contains("disabled_frontend_modules"))
    {
        pull_nav(client, store, acct).await?;
    }
    Ok((flushed, pulled))
}

/// Reconciles local drafts with the hub's (the web's drafts, `/spa/drafts`).
/// A hub without the route (older theme) has none. Returns rows changed.
pub async fn pull_drafts<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
) -> Result<usize, SyncError> {
    let list = match client.drafts(DRAFT_TYPES).await {
        Ok(l) => l,
        Err(ApiError::Rejected { status: 404, .. }) => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let rows: Vec<DraftRow> = list
        .into_iter()
        .map(|d| DraftRow {
            mid: d.server_mid,
            scope: d.scope,
            updated: d.updated,
            title: d.title,
            body: d.body,
            // The draft's summary, slug and categories ride in `extra`
            // locally (`Client::draft_save` lifts them out again).
            extra: {
                let mut x = d.extra;
                for (k, v) in [
                    ("summary", d.summary),
                    ("slug", d.slug),
                    ("category", d.category),
                ] {
                    if !v.is_empty() {
                        if !x.is_object() {
                            x = serde_json::json!({});
                        }
                        x[k] = v.into();
                    }
                }
                if x.is_null() {
                    String::new()
                } else {
                    x.to_string()
                }
            },
        })
        .collect();
    Ok(store.merge_drafts(acct, &rows)?)
}

/// How old the cached connection list may get before a sync refreshes it (SYNC-DESIGN A1).
pub const CONNECTIONS_EVERY: i64 = 6 * 3600;

/// Replaces the cached list of our channel's chat rooms. A channel without the
/// Chatrooms app has none.
pub async fn pull_chat_rooms<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
) -> Result<usize, SyncError> {
    let rooms = match client.chat_rooms(&acct.channel).await {
        Ok(r) => r,
        Err(ApiError::Rejected { status: 403, .. }) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let rows: Vec<ChatRoomRow> = rooms
        .into_iter()
        .map(|r| ChatRoomRow {
            id: r.id,
            name: r.name,
            expire: r.expire,
            in_room: r.in_room,
        })
        .collect();
    store.replace_chat_rooms(acct, &rows)?;
    Ok(rows.len())
}

/// Fetches a room's new messages; returns how many were new.
pub async fn pull_chat<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    room: i64,
) -> Result<usize, SyncError> {
    let since = store.chat_since(acct, room)?;
    let after = store.chat_last_id(acct, room)?;
    let page = client
        .chat_messages(&acct.channel, room, since.as_deref(), after)
        .await?;
    let rows: Vec<ChatMessageRow> = page
        .messages
        .into_iter()
        .map(|m| ChatMessageRow {
            id: m.id,
            body: m.body,
            created: m.created,
            author_name: m.author_name,
            author_hash: m.author_hash,
        })
        .collect();
    let present: Vec<&str> = page.presence.iter().map(|p| p.name.as_str()).collect();
    Ok(store.add_chat_messages(acct, room, &rows, &present.join(", "), &page.viewer_hash)?)
}

/// How old the cached nav, widget layout and saved searches may get.
pub const HUB_DOCS_EVERY: i64 = 30 * 60;

/// Caches the hub documents the TUI's layout needs, in `hub_docs`: the parts
/// of `/spa/nav` the nav column uses (`"nav"`), the shared widget layout
/// (`"widget_layout"`, `""` when never customised), the post/composer window
/// modes and the user's own keys (`"spa_prefs"`), the saved searches (`"saved_searches"`) and the
/// names of the channel's enabled features (`"features"`, e.g. `dislike`).
pub async fn pull_nav<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
) -> Result<(), SyncError> {
    let d = client.nav().await?;
    let keep: serde_json::Map<String, serde_json::Value> = [
        "banner",
        "pinned",
        "pinned_paths",
        "featured",
        "installed_apps",
        // `is_admin` lists the Admin page.
        "viewer",
        // The default article language (`Handlers/Nav.php`).
        "language",
    ]
    .into_iter()
    .filter_map(|k| d.get(k).map(|v| (k.to_owned(), v.clone())))
    .collect();
    store.put_doc(acct, "nav", &serde_json::Value::Object(keep).to_string())?;
    let spa = client.spa_prefs().await?;
    let mut layout = spa["widget_layout"].as_str().unwrap_or_default().to_owned();
    // Edits not sent yet stay visible on top of the hub's copy.
    for r in store.outbox_open(acct)? {
        if r.kind == OutboxKind::WidgetSlot {
            layout = set_slot(&layout, &r.target, &json_or_null(&r.body));
        }
    }
    store.put_doc(acct, "widget_layout", &layout)?;
    let modes = serde_json::json!({
        "post_mode": spa["post_mode"],
        "composer_mode": spa["composer_mode"],
        // Frontend-only modules switched away from their default (Settings →
        // Integrations; `spa-core/src/store/disabled-frontend-modules.ts`).
        "disabled_frontend_modules": spa["disabled_frontend_modules"],
        // Keys changed in the web's Settings → Keyboard (`Handlers/Keymap.php`).
        "keymap": spa["keymap"],
    });
    store.put_doc(acct, "spa_prefs", &modes.to_string())?;
    let saved = client.saved_searches().await?;
    store.put_doc(acct, "saved_searches", &saved.to_string())?;
    // `Handlers/Settings.php` getFeaturesSettings: `{features:[{name, enabled, …}]}`.
    let f = client.get_data("/spa/settings/features").await?;
    let on: Vec<serde_json::Value> = f["features"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| x["enabled"].as_bool() == Some(true))
        .map(|x| x["name"].clone())
        .collect();
    store.put_doc(acct, "features", &serde_json::Value::Array(on).to_string())?;
    Ok(())
}

/// Read-only hub documents the TUI's widgets show, by name (the TUI asks for
/// names, never paths). Cached in `hub_docs` as `w:<name>`.
/// A route segment: lower case, digits, `-` and `_`.
fn slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn widget_doc_path(name: &str, nick: &str) -> Option<String> {
    Some(match name {
        "birthdays" => "/spa/connections/birthdays".into(),
        "scheduled" => "/spa/scheduled".into(),
        "channel_activities" => "/spa/channel-activities".into(),
        "delivery" => "/spa/delivery".into(),
        "tasks" => "/spa/tasks".into(),
        "account" => "/spa/settings/account".into(),
        "siteinfo" => "/spa/siteinfo".into(),
        "widget_templates" => "/spa/widget-templates".into(),
        "moderate" => "/spa/moderate".into(),
        // The settings and admin pages' sections (`Handlers/Settings.php`,
        // `Handlers/Admin.php` get).
        n if n.starts_with("set_") && slug(&n[4..]) => format!("/spa/settings/{}", &n[4..]),
        n if n.starts_with("adm_") && slug(&n[4..]) => format!("/spa/admin/{}", &n[4..]),
        // Settings, directory and admin section pages (`tui/pages.rs`).
        "profiles" => "/spa/profiles".into(),
        "blocked" => "/spa/blocklist".into(),
        "blocked_settings" => "/spa/blocklist/settings".into(),
        "permcats" => "/spa/connections/permcats".into(),
        "groups" => "/spa/privacy-groups".into(),
        "tokens" => "/spa/tokens".into(),
        "sources" => "/spa/sources".into(),
        "pubsites" => "/spa/pubsites".into(),
        "invite" => "/spa/invite".into(),
        "addressbooks" => "/spa/addressbook".into(),
        "viewconnections" => format!("/spa/profile/{nick}/connections"),
        "help_nav" => "/spa/help/nav?section=user&lang=en".into(),
        n if ["profiles:", "groups:", "groupadd:", "addressbook:", "help:"]
            .iter()
            .any(|p| n.starts_with(p)) =>
        {
            let (kind, arg) = n.split_once(':')?;
            let id: u64 = arg.parse().unwrap_or(0);
            match kind {
                "profiles" if id > 0 => format!("/spa/profiles/{id}"),
                "groups" if id > 0 => format!("/spa/privacy-groups/{id}"),
                "groupadd" if id > 0 => format!("/spa/privacy-groups/{id}/members"),
                "addressbook" if id > 0 => format!("/spa/addressbook/{id}"),
                // Help topics are paths of slugs (`Handlers/Help.php` keeps
                // only `[A-Za-z0-9_-/]` too).
                "help"
                    if arg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-/".contains(&b)) =>
                {
                    format!("/spa/help/topic?section=user&lang=en&format=raw&topic={arg}")
                }
                _ => return None,
            }
        }
        // core's datetime_convert takes relative times (`Handlers/Cal.php`).
        "events" => format!("/spa/cal/{nick}?start=now&end=%2B30%20days"),
        "activity" => format!("/spa/profile/{nick}/activity"),
        // The channel page's widgets (`Handlers/Profile.php`, `StreamWidgets.php`).
        "profile" => format!("/spa/profile/{nick}"),
        "tags" | "categories" | "archive" => {
            format!("/spa/stream-widgets/{name}?channel_nick={nick}")
        }
        "popular" => format!("/spa/stream-widgets/popular?channel_nick={nick}&limit=5"),
        // The notepad page and its widgets (`Handlers/Notes.php`; notes are
        // owner-only, so no nick).
        "notes" => "/spa/notes?limit=50".into(),
        // The Jellyfin page: who sees "now playing" (`Handlers/JellyfinNowPlaying.php`).
        "jf_np" => "/spa/jellyfin-nowplaying".into(),
        "note_tags" | "note_categories" | "note_archive" => {
            format!("/spa/stream-widgets/{}?type=notes", &name[5..])
        }
        // The articles / cards pages (`Concerns/ItemCollection.php` getList;
        // `pull_widget_doc` walks the pages) and their widgets.
        "articles" | "cards" => format!("/spa/{name}/{nick}"),
        // The webpages page (`Handlers/Webpages.php` get): the list (no
        // text), and one page by item id (`webpage:<iid>`, owner only).
        "webpages" => format!("/spa/webpages/{nick}"),
        w if w.starts_with("webpage:") => {
            let iid: u64 = w[8..].parse().ok()?;
            format!("/spa/webpages/{nick}?iid={iid}")
        }
        "article_tags" | "article_categories" | "article_archive" | "card_tags"
        | "card_categories" | "card_archive" => {
            let (kind, w) = name.split_once('_')?;
            format!("/spa/stream-widgets/{w}?type={kind}s&channel_nick={nick}")
        }
        // The wiki page (`Handlers/Wiki.php` get): the wikis, one wiki's
        // pages (`wiki:<url name>`) and one page (`wikipage:<wiki>/<page>`).
        "wikis" => format!("/spa/wiki/{nick}"),
        // The bookmarks page (`Handlers/Bookmarks.php` getAllBookmarks): `{menus}`.
        "bookmarks" => "/spa/bookmarks".into(),
        // The channels page (`Handlers/Manage.php` get): the account's channels.
        "manage" => "/spa/manage".into(),
        // The photos page (`Handlers/Photos.php`): albums, one album's photos.
        "photos" => format!("/spa/photos/{nick}/albums"),
        a if a.starts_with("album:") => {
            let hash = solidified_api::photo_id(&a[6..]).ok()?;
            format!("/spa/photos/{nick}/album/{hash}")
        }
        // The public stream: pulled into stream "pubstream" (`pull_widget_doc`),
        // the doc only marks when.
        "pubstream" => "/spa/pubstream".into(),
        // The network stream through the filter widget's params (`net?<query>`,
        // pulled into stream "filtered" by `pull_widget_doc`) and the
        // widget's lists: folders, recent languages, privacy groups.
        q if q.starts_with("net?") => format!("/spa/network?{}", &q[4..]),
        "folders" => "/spa/folders".into(),
        "stream_langs" => "/spa/network/langs".into(),
        "privacy_groups" => "/spa/privacy-groups".into(),
        // Who a new DM can go to (core's `Module/Acl.php`; `pull_widget_doc`).
        "dm_recipients" => "/acl?type=m&count=500".into(),
        // Who a post's audience can name: groups and connections.
        "acl" => "/acl?count=500".into(),
        // The directory (`Handlers/Directory.php`): first page, suggestions,
        // or a search (`dir:<text>`).
        "directory" => "/spa/directory".into(),
        "dir_suggest" => "/spa/directory?suggest=1".into(),
        q if q.starts_with("dir:") && q.len() > 4 => {
            format!("/spa/directory?search={}", enc(&q[4..]))
        }
        w if w.starts_with("wiki:") => format!("/spa/wiki/{nick}/{}", url_name(&w[5..])?),
        w if w.starts_with("wikipage:") => {
            let (wiki, page) = w[9..].split_once('/')?;
            format!("/spa/wiki/{nick}/{}/{}", url_name(wiki)?, url_name(page)?)
        }
        // One month of the calendar view: `cal:YYYY-MM`.
        m if m.starts_with("cal:") => {
            let (y, mo) = m[4..].split_once('-')?;
            let (y, mo): (u32, u32) = (y.parse().ok()?, mo.parse().ok()?);
            if m.len() != 11 || !(1..=12).contains(&mo) {
                return None;
            }
            let (ny, nm) = if mo == 12 { (y + 1, 1) } else { (y, mo + 1) };
            format!("/spa/cal/{nick}?start={y:04}-{mo:02}-01&end={ny:04}-{nm:02}-01")
        }
        _ => return None,
    })
}

/// A wiki url name (`solidified_api::wiki_name_encode` output) as a path part.
fn url_name(s: &str) -> Option<&str> {
    (!s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.~()".contains(c)))
    .then_some(s)
}

/// Percent-encodes a query value (RFC 3986 unreserved characters kept).
pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The path a per-placement widget's settings ask for, as the web builds it:
/// RSS (`/spa/rss-feed`), weather (`/spa/weather`), and the stream cards
/// (`/spa/network`, `hq/widgets/FilterPostsWidget.tsx` `filterParams`;
/// saved-search cards use that search's params). `None`: not set up.
pub fn instance_doc_path(
    id: &str,
    c: &serde_json::Value,
    saved: &serde_json::Value,
) -> Option<String> {
    let s = |k: &str| c[k].as_str().unwrap_or("");
    let query = |p: &[(String, String)]| {
        p.iter()
            .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
            .collect::<Vec<_>>()
            .join("&")
    };
    let mut p: Vec<(String, String)> = Vec::new();
    match id {
        "blocks.rss" if !s("url").is_empty() => {
            let n = c["count"].as_u64().unwrap_or(5).clamp(1, 20);
            Some(format!("/spa/rss-feed?url={}&limit={n}", enc(s("url"))))
        }
        "blocks.weather" if !s("location").is_empty() => {
            let unit = if s("unit") == "f" { "f" } else { "c" };
            Some(format!(
                "/spa/weather?place={}&unit={unit}",
                enc(s("location"))
            ))
        }
        "hq.filter_posts" => {
            if !s("preset").is_empty() {
                p.push((s("preset").into(), "1".into()));
            }
            match s("scope").split_once(':') {
                _ if s("scope") == "forums" => p.push(("forums".into(), "1".into())),
                Some(("g", gid)) => p.push(("gid".into(), gid.into())),
                Some(("f", cid)) => {
                    p.push(("cid".into(), cid.into()));
                    p.push(("xchan_label".into(), s("scopeLabel").into()));
                }
                _ => {}
            }
            if c["unseen"].as_bool() == Some(true) {
                p.push(("unseen".into(), "1".into()));
            }
            Some(format!("/spa/network?{}", query(&p)))
        }
        "hq.saved_search_posts" => {
            let id = c["searchId"].as_i64()?;
            let search = saved
                .as_array()?
                .iter()
                .find(|x| x["id"].as_i64() == Some(id))?;
            for (k, v) in search["params"].as_object()? {
                let v = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                p.push((k.clone(), v));
            }
            if c["unseen"].as_bool() == Some(true) {
                p.push(("unseen".into(), "1".into()));
            }
            Some(format!("/spa/network?{}", query(&p)))
        }
        _ => None,
    }
}

/// A layout entry by instance key, anywhere in the layout: (widget id, config).
fn layout_entry(layout: &serde_json::Value, key: &str) -> Option<(String, serde_json::Value)> {
    layout["modules"]
        .as_object()?
        .values()
        .filter_map(serde_json::Value::as_object)
        .flat_map(|slots| slots.values())
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .find(|e| e["key"].as_str() == Some(key))
        .map(|e| {
            (
                e["id"].as_str().unwrap_or("").to_owned(),
                e["config"].clone(),
            )
        })
}

/// Fetches one widget document into `hub_docs` (`w:<name>`): a shared one
/// (`widget_doc_path`), or `i:<instance key>`, whose request is built from that
/// entry's settings in the cached layout (so callers name an entry, never a URL).
pub async fn pull_widget_doc<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    name: &str,
) -> Result<(), SyncError> {
    let cached = |k: &str| -> Result<serde_json::Value, SyncError> {
        Ok(store
            .doc(acct, k)?
            .and_then(|(v, _)| serde_json::from_str(&v).ok())
            .unwrap_or_default())
    };
    let path = match name.strip_prefix("i:") {
        Some(key) => layout_entry(&cached("widget_layout")?, key).and_then(|(id, c)| {
            instance_doc_path(&id, &c, &cached("saved_searches").unwrap_or_default())
        }),
        None => widget_doc_path(name, &acct.channel),
    }
    .ok_or_else(|| ApiError::Invalid(format!("unknown widget document {name:?}")))?;
    if name == "pubstream" {
        // Only while the TUI shows it: a public stream changes all the time.
        pull_stream(client, store, acct, "pubstream").await?;
        store.put_doc(acct, "w:pubstream", "{}")?;
        return Ok(());
    }
    if let Some(query) = name.strip_prefix("net?") {
        pull_filtered(client, store, acct, query).await?;
        // One filtered stream at a time: older answers no longer describe it.
        store.forget_docs(acct, "w:net?")?;
        store.put_doc(acct, &format!("w:{name}"), "{}")?;
        return Ok(());
    }
    let data = if matches!(name, "articles" | "cards") {
        collection_pages(client, &path).await?
    } else if name == "dm_recipients" {
        client.dm_recipients().await?
    } else if name == "acl" {
        client.acl_entries().await?
    } else if matches!(name, "tokens" | "profiles" | "permcats") {
        client.get_envelope(&path).await?
    } else {
        client.get_data(&path).await?
    };
    store.put_doc(acct, &format!("w:{name}"), &data.to_string())?;
    Ok(())
}

/// Pages of a filtered stream kept (20 entries each).
const FILTERED_PAGES: u32 = 3;

/// The network stream through the web's filter params, into stream
/// `"filtered"`: exactly what the hub listed (no thread pulls; opening a post
/// fetches its comments).
async fn pull_filtered<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    query: &str,
) -> Result<(), SyncError> {
    let mut listed = Vec::new();
    let mut start = 0;
    for _ in 0..FILTERED_PAGES {
        let page = client
            .network_filtered(start, Order::Commented, query)
            .await?;
        let rows: Vec<ItemRow> = page.items.iter().map(item_row).collect();
        store.upsert_stream_changed(acct, "filtered", &rows)?;
        listed.extend(page.items.iter().map(|i| i.uuid.clone()));
        if !page.meta.has_more || page.items.is_empty() {
            break;
        }
        start = page.meta.offset + page.meta.root_count;
    }
    store.prune_stream(acct, "filtered", &listed, None)?;
    Ok(())
}

/// Most articles / cards kept in a list doc: the hub pages them by the
/// channel's `itemspage` (10 by default, 30 at most).
const COLLECTION_MAX: usize = 100;

/// All pages of an article / card list, newest first, up to `COLLECTION_MAX`.
async fn collection_pages<A: AuthProvider>(
    client: &Client<A>,
    path: &str,
) -> Result<serde_json::Value, SyncError> {
    let mut all: Vec<serde_json::Value> = Vec::new();
    let mut page_len = None;
    while all.len() < COLLECTION_MAX {
        let page = client
            .get_data(&format!("{path}?start={}", all.len()))
            .await?;
        let page = page.as_array().cloned().unwrap_or_default();
        let n = page.len();
        all.extend(page);
        // An empty or short page is the last one.
        if n == 0 || page_len.is_some_and(|l| n < l) {
            break;
        }
        page_len.get_or_insert(n);
    }
    Ok(serde_json::Value::Array(all))
}

fn json_or_null(s: &str) -> serde_json::Value {
    serde_json::from_str(s).unwrap_or_default()
}

/// The shared widget layout (pconfig `spa/widget_layout`, a JSON string; ""
/// when never customised) with one `module/slot` set to `entries`, or reset to
/// the registry defaults when `entries` is null, like the web's
/// `saveSlotLayout`. Returns "" once nothing is customised any more.
pub fn set_slot(layout: &str, target: &str, entries: &serde_json::Value) -> String {
    use serde_json::{Map, Value, json};
    let (module, slot) = target.split_once('/').unwrap_or((target, ""));
    let mut l: Value = serde_json::from_str(layout).unwrap_or_default();
    if l["version"] != 1 || !l["modules"].is_object() {
        // Nothing usable, or PHP's empty map (`[]`).
        l = json!({"version": 1, "modules": {}});
    }
    let modules = l["modules"].as_object_mut().expect("set above");
    let slots = modules
        .entry(module)
        .or_insert_with(|| Value::Object(Map::new()));
    if !slots.is_object() {
        *slots = Value::Object(Map::new());
    }
    let slots = slots.as_object_mut().expect("set above");
    if entries.is_null() {
        slots.remove(slot);
    } else {
        slots.insert(slot.to_owned(), entries.clone());
    }
    if slots.is_empty() {
        modules.remove(module);
    }
    if modules.is_empty() {
        String::new()
    } else {
        l.to_string()
    }
}

/// Replaces the cached connection list with the hub's.
pub async fn pull_connections<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
) -> Result<usize, SyncError> {
    let rows: Vec<ConnectionRow> = client
        .connections()
        .await?
        .into_iter()
        .map(|c| ConnectionRow {
            id: c.id,
            name: c.name,
            address: c.address,
            url: c.url,
            photo: c.photo,
            network: c.network,
            is_forum: c.is_forum,
            connected: c.connected,
            role: c.role,
            pending: c.pending,
            status: serde_json::to_string(&c.status).unwrap_or_else(|_| "[]".into()),
            unreachable: c.unreachable,
        })
        .collect();
    store.replace_connections(acct, &rows)?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::set_slot;
    use serde_json::{Value, json};

    #[test]
    fn set_slot_edits_one_slot_and_resets_to_nothing() {
        let l = set_slot(
            "",
            "network/right",
            &json!(["a", {"id": "b", "key": "b#1"}]),
        );
        let l = set_slot(&l, "hq/header", &json!([]));
        let v: Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["version"], 1);
        assert_eq!(v["modules"]["network"]["right"][1]["key"], "b#1");
        assert_eq!(
            v["modules"]["hq"]["header"],
            json!([]),
            "empty = removed all"
        );
        let l = set_slot(&l, "hq/header", &Value::Null);
        assert!(!l.contains("hq"), "reset drops the module");
        assert_eq!(set_slot(&l, "network/right", &Value::Null), "");
        // PHP encodes an empty modules map as [].
        let php = r#"{"version":1,"modules":[]}"#;
        assert!(set_slot(php, "chat/right", &json!(["x"])).contains("\"chat\""));
    }

    #[test]
    fn per_placement_requests_follow_the_web() {
        use super::{instance_doc_path, layout_entry};
        let saved =
            json!([{"id": 7, "label": "rust", "params": {"search": "rust & go", "star": 1}}]);
        let p = |id, c| instance_doc_path(id, &c, &saved);
        assert_eq!(
            p(
                "blocks.rss",
                json!({"url": "https://e.org/feed?a=1", "count": 3})
            )
            .unwrap(),
            "/spa/rss-feed?url=https%3A%2F%2Fe.org%2Ffeed%3Fa%3D1&limit=3"
        );
        assert_eq!(
            p(
                "blocks.weather",
                json!({"location": "New York", "unit": "f"})
            )
            .unwrap(),
            "/spa/weather?place=New%20York&unit=f"
        );
        assert_eq!(
            p(
                "hq.filter_posts",
                json!({"preset": "star", "scope": "g:4", "unseen": true})
            )
            .unwrap(),
            "/spa/network?star=1&gid=4&unseen=1"
        );
        assert_eq!(
            p("hq.saved_search_posts", json!({"searchId": 7})).unwrap(),
            "/spa/network?search=rust%20%26%20go&star=1"
        );
        assert_eq!(p("hq.saved_search_posts", json!({"searchId": 8})), None);
        assert_eq!(p("blocks.rss", json!({})), None, "not set up");
        let l = json!({"version": 1, "modules": {"hq": {"right": [
            {"id": "blocks.rss", "key": "blocks.rss#ab", "config": {"url": "u"}}]}}});
        assert_eq!(layout_entry(&l, "blocks.rss#ab").unwrap().0, "blocks.rss");
        use super::widget_doc_path;
        assert_eq!(
            widget_doc_path("cal:2026-12", "me").unwrap(),
            "/spa/cal/me?start=2026-12-01&end=2027-01-01"
        );
        assert_eq!(widget_doc_path("cal:2026-13", "me"), None);
        assert_eq!(
            widget_doc_path("webpage:42", "me").unwrap(),
            "/spa/webpages/me?iid=42"
        );
        assert_eq!(widget_doc_path("webpage:42&x=1", "me"), None);
        assert_eq!(
            widget_doc_path("webpages", "me").unwrap(),
            "/spa/webpages/me"
        );
        assert_eq!(
            widget_doc_path("card_tags", "me").unwrap(),
            "/spa/stream-widgets/tags?type=cards&channel_nick=me"
        );
        assert_eq!(
            widget_doc_path("articles", "me").unwrap(),
            "/spa/articles/me"
        );
        assert_eq!(
            widget_doc_path("wikipage:Notes/My(20)page", "me").unwrap(),
            "/spa/wiki/me/Notes/My(20)page"
        );
        assert_eq!(widget_doc_path("wiki:a/b", "me"), None);
        assert_eq!(
            widget_doc_path("set_profile", "me").unwrap(),
            "/spa/settings/profile"
        );
        assert_eq!(widget_doc_path("set_../x", "me"), None);
        assert_eq!(
            widget_doc_path("adm_db-updates", "me").unwrap(),
            "/spa/admin/db-updates"
        );
        assert_eq!(
            widget_doc_path("groups:7", "me").unwrap(),
            "/spa/privacy-groups/7"
        );
        assert_eq!(widget_doc_path("groups:x", "me"), None);
        assert_eq!(
            widget_doc_path("help:1-basics/network", "me").unwrap(),
            "/spa/help/topic?section=user&lang=en&format=raw&topic=1-basics/network"
        );
        assert_eq!(widget_doc_path("help:a&b", "me"), None);
        assert_eq!(
            widget_doc_path("dir:Ann B&c", "me").unwrap(),
            "/spa/directory?search=Ann%20B%26c"
        );
        assert_eq!(widget_doc_path("dir:", "me"), None);
        assert_eq!(
            widget_doc_path("album:ab-12", "me").unwrap(),
            "/spa/photos/me/album/ab-12"
        );
        assert_eq!(widget_doc_path("album:../x", "me"), None);
        assert_eq!(widget_doc_path("wikipage:a/b/c", "me"), None);
        assert_eq!(widget_doc_path("cal:2026-1/x", "me"), None);
    }
}
