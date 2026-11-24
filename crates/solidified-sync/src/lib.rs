//! Content pull/push engine and notification sources (SYNC-DESIGN Part A).

mod flush;
mod transport;

pub use flush::{FlushReport, UNKNOWN_DELAY, flush_outbox};
pub use transport::{POLL_IDLE, POLL_WATCHED, PollingTransport, Transport, store_notifications};

use solidified_api::{ApiError, AuthProvider, Client, Item, Order};
use solidified_store::{Account, ChatMessageRow, ChatRoomRow, ConnectionRow, ItemRow, Store};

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
    let mut report = PullReport::default();
    let mut start = 0;
    while report.pages < MAX_PAGES {
        let page = client.network(start, Order::Commented).await?;
        report.pages += 1;
        report.fetched += page.items.len();
        let rows: Vec<ItemRow> = page.items.iter().map(item_row).collect();
        let changed = store.upsert_stream_changed(acct, "network", &rows)?;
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
    let pulled = pull_network(client, store, acct).await?;
    let stale = store
        .connections_age(acct)?
        .is_none_or(|age| age > CONNECTIONS_EVERY);
    if flushed.connections_changed || stale {
        pull_connections(client, store, acct).await?;
    }
    Ok((flushed, pulled))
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
    let page = client
        .chat_messages(&acct.channel, room, since.as_deref())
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
