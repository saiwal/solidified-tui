//! Content pull/push engine and notification sources (SYNC-DESIGN Part A).

mod flush;
mod transport;

pub use flush::{FlushReport, UNKNOWN_DELAY, flush_outbox};
pub use transport::{POLL_IDLE, POLL_WATCHED, PollingTransport, Transport, store_notifications};

use solidified_api::{ApiError, AuthProvider, Client, Item, Order};
use solidified_store::{Account, ItemRow, Store};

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
}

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
        let changed = store.upsert_stream(acct, "network", &rows)?;
        report.changed += changed;
        if changed == 0 || !page.meta.has_more {
            break;
        }
        start = page.meta.offset + page.meta.root_count;
    }
    Ok(report)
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
    Ok((flushed, pulled))
}
