//! Outbox flushing (SYNC-DESIGN A2, A3).

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

use solidified_api::{ApiError, AuthProvider, Client, Item, Order};
use solidified_render::plain_text;
use solidified_store::{Account, OutboxKind, OutboxRow, OutboxState, Store};

use crate::{SyncError, item_row};

/// Wait before looking for a write whose response was lost, so a request still
/// being processed has time to land (SYNC-DESIGN A3).
pub const UNKNOWN_DELAY: i64 = 30;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FlushReport {
    pub sent: usize,
    pub retrying: usize,
    pub unknown: usize,
    pub failed: usize,
    /// The hub rejected our credentials; the remaining rows were left for later.
    pub auth_failed: bool,
    /// A connect/approve went out: the connection list is stale.
    pub connections_changed: bool,
    /// A chat message went out: the room has news.
    pub chat_sent: bool,
}

/// Sends every due outbox row of `acct`. `now` is unix seconds.
///
/// Rows are sent one at a time, oldest first; a reply that was waiting on a post
/// becomes due as soon as the post is sent, within the same call.
/// ponytail: one request in flight; SYNC-DESIGN allows 2 if flushing ever feels slow.
pub async fn flush_outbox<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    now: i64,
) -> Result<FlushReport, SyncError> {
    let mut report = FlushReport::default();
    loop {
        let mut progressed = false;
        for row in store.due(acct, now)? {
            if !store.claim(row.id)? {
                continue; // another flusher has it
            }
            match send(client, store, acct, &row).await {
                Ok(()) => {
                    report.sent += 1;
                    report.connections_changed |=
                        matches!(row.kind, OutboxKind::Connect | OutboxKind::Approve);
                    report.chat_sent |= row.kind == OutboxKind::Chat;
                    progressed = true;
                }
                Err(SyncError::Api(e)) => {
                    let auth = matches!(e, ApiError::Auth(_));
                    match on_error(store, &row, e, now)? {
                        OutboxState::Unknown => report.unknown += 1,
                        OutboxState::Failed => report.failed += 1,
                        _ => report.retrying += 1,
                    }
                    if auth {
                        report.auth_failed = true;
                        return Ok(report);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if !progressed {
            return Ok(report);
        }
    }
}

async fn send<A: AuthProvider>(
    client: &Client<A>,
    store: &mut Store,
    acct: &Account,
    row: &OutboxRow,
) -> Result<(), SyncError> {
    let key = &row.idempotency_key;
    match row.kind {
        OutboxKind::Post => {
            let server = match row.state {
                OutboxState::Unknown => find_post(client, acct, row).await?,
                _ => None,
            };
            let server = match server {
                Some(s) => s,
                None => client.create_post(&row.title, &row.body, key).await?,
            };
            store.finish_post(acct, row.id, &item_row(&server))?;
        }
        OutboxKind::Comment => {
            let found = match row.state {
                OutboxState::Unknown => client
                    .comments(&row.target)
                    .await?
                    .into_iter()
                    .find(|c| is_ours(c, acct, row)),
                _ => None,
            };
            let (uuid, mid) = match found {
                Some(c) => (c.uuid, c.mid),
                None => {
                    let c = client.comment(&row.target, &row.body, key).await?;
                    (c.uuid, c.mid)
                }
            };
            store.finish_comment(acct, row.id, &uuid, &mid)?;
        }
        OutboxKind::React => {
            // The endpoint toggles, so read first and only send on a difference.
            let want = row.desired.unwrap_or(true);
            let item = client.item(&row.target).await?;
            if item.viewer_liked == want {
                store.finish_react(acct, row.id, want, item.like_count)?;
            } else {
                let r = client.toggle_like(&row.target, key).await?;
                if r.liked() != want {
                    // Changed elsewhere between our read and toggle; re-read next time.
                    return Err(ApiError::Server {
                        status: 409,
                        message: "like state changed concurrently".into(),
                    }
                    .into());
                }
                store.finish_react(acct, row.id, r.liked(), r.like_count)?;
            }
        }
        OutboxKind::NotifySeen => {
            let id: i64 = row
                .target
                .parse()
                .map_err(|_| ApiError::Invalid(format!("bad notification id {:?}", row.target)))?;
            match client.mark_notification_seen(id).await {
                // Already gone on the hub: nothing left to mark.
                Ok(()) | Err(ApiError::Rejected { status: 404, .. }) => {}
                Err(e) => return Err(e.into()),
            }
            store.finish_simple(row.id)?;
        }
        OutboxKind::NotifyAllSeen => {
            client.mark_all_notifications_seen().await?;
            store.finish_simple(row.id)?;
        }
        OutboxKind::Connect => {
            client.connect(&row.target).await?;
            store.finish_simple(row.id)?;
        }
        OutboxKind::Approve => {
            let id: i64 = row
                .target
                .parse()
                .map_err(|_| ApiError::Invalid(format!("bad connection id {:?}", row.target)))?;
            client.approve_connection(id).await?;
            store.finish_simple(row.id)?;
        }
        OutboxKind::Chat => {
            let room: i64 = row
                .target
                .parse()
                .map_err(|_| ApiError::Invalid(format!("bad chat room {:?}", row.target)))?;
            let landed = match row.state {
                OutboxState::Unknown => {
                    let page = client
                        .chat_messages(&acct.channel, room, Some(&row.lookup_since))
                        .await?;
                    page.messages.iter().any(|m| {
                        m.author_hash == page.viewer_hash
                            && fingerprint(&m.body) == fingerprint(&row.body)
                    })
                }
                _ => false,
            };
            if !landed {
                client
                    .chat_send(&acct.channel, room, &row.body, key)
                    .await?;
            }
            store.finish_simple(row.id)?;
        }
    }
    Ok(())
}

/// Our own recent post with the same text, if the lost request did land.
async fn find_post<A: AuthProvider>(
    client: &Client<A>,
    acct: &Account,
    row: &OutboxRow,
) -> Result<Option<Item>, SyncError> {
    let page = client.network(0, Order::Created).await?;
    Ok(page.items.into_iter().find(|i| is_ours(i, acct, row)))
}

fn is_ours(item: &Item, acct: &Account, row: &OutboxRow) -> bool {
    let host = acct.hub.split("://").nth(1).unwrap_or(&acct.hub);
    item.author.address == format!("{}@{host}", acct.channel)
        && item.created.as_str() >= row.lookup_since.as_str()
        && item.title.trim() == row.title.trim()
        && fingerprint(&item.body) == fingerprint(&row.body)
}

/// Text as the user sees it, so the hub's save-time rewriting (linkified tags and
/// URLs, markdown → BBCode) doesn't break the match.
fn fingerprint(body: &str) -> String {
    plain_text(body)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

/// Records a failed attempt and returns the state the row ended in.
fn on_error(
    store: &mut Store,
    row: &OutboxRow,
    e: ApiError,
    now: i64,
) -> Result<OutboxState, SyncError> {
    let msg = e.to_string();
    let may_have_landed = !row.kind.is_idempotent();
    let state = match &e {
        ApiError::Connect(_) | ApiError::Csrf => OutboxState::RetryWait,
        // Possibly processed: never resend a post or comment blindly.
        ApiError::Network(_) | ApiError::Server { .. } | ApiError::Decode(_) if may_have_landed => {
            OutboxState::Unknown
        }
        ApiError::Network(_) | ApiError::Server { .. } | ApiError::Decode(_) => {
            OutboxState::RetryWait
        }
        ApiError::Auth(_) | ApiError::RateLimited { .. } => OutboxState::RetryWait,
        ApiError::Rejected { status: 408, .. } => OutboxState::RetryWait,
        ApiError::Rejected { .. } | ApiError::Invalid(_) => OutboxState::Failed,
    };
    match state {
        OutboxState::Unknown => store.set_unknown(row.id, now + UNKNOWN_DELAY, &msg)?,
        OutboxState::Failed => store.set_failed(row.id, &msg)?,
        _ => {
            let wait = match e {
                ApiError::RateLimited {
                    retry_after: Some(s),
                } => s as i64,
                ApiError::Auth(_) => 300,
                _ => backoff(row.attempts),
            };
            store.set_retry(row.id, now + wait, &msg)?;
        }
    }
    Ok(state)
}

/// Full-jitter exponential backoff: random in [1, min(900, 2·2^(attempts-1))] seconds.
fn backoff(attempts: u32) -> i64 {
    let cap = 2i64
        .saturating_mul(1 << attempts.saturating_sub(1).min(20))
        .min(900);
    let r = RandomState::new().hash_one(attempts) as i64;
    1 + r.rem_euclid(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_is_capped() {
        for a in 0..40 {
            let b = backoff(a);
            let cap = 2i64
                .saturating_mul(1 << a.saturating_sub(1).min(20))
                .min(900);
            assert!((1..=cap).contains(&b), "attempt {a}: {b}");
        }
    }

    #[test]
    fn fingerprint_ignores_hub_rewriting() {
        assert_eq!(
            fingerprint("see #tag and https://x.org"),
            fingerprint(
                "see #[zrl=https://hub/search?tag=tag]tag[/zrl] and [url=https://x.org]https://x.org[/url]"
            )
        );
        assert_ne!(fingerprint("a"), fingerprint("b"));
    }
}
