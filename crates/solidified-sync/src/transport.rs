//! How the daemon learns the hub has something new (ARCHITECTURE §6, SYNC-DESIGN A4).
//!
//! Polling, woken early by the hub's optional live layer (`live.rs`): a
//! `notify` frame kicks the poll, and while the socket is up the poll is only
//! a slow safety net (`POLL_LIVE`). Without it nothing changes.
//!
//! ponytail: one transport plus a kick rather than a second `Transport`: the
//! socket carries ids only, so the list comes from the same GET either way.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use solidified_api::{ApiError, AuthProvider, Client, Notification};
use solidified_store::{Account, NotificationRow, Store};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};

/// A source of notification changes.
pub trait Transport: Send {
    /// Waits until the hub's notifications differ from the last ones returned,
    /// then returns the current list. The first call returns immediately.
    fn next(&mut self) -> impl Future<Output = Result<Vec<Notification>, ApiError>> + Send;
}

/// Poll interval while a TUI is open / otherwise, and the error backoff ceiling.
pub const POLL_WATCHED: Duration = Duration::from_secs(30);
pub const POLL_IDLE: Duration = Duration::from_secs(120);
/// Safety poll while the live socket is up (it says when to poll sooner).
pub const POLL_LIVE: Duration = Duration::from_secs(600);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

/// Polls `GET /spa/notifications`, which has no side effects. Deliberately not
/// core's `/sse_bs`: every GET there clears the channel's pending browser toasts.
///
/// ponytail: no battery awareness; the idle interval is the only power saving.
pub struct PollingTransport<A> {
    client: Arc<Client<A>>,
    /// Set by the daemon while a TUI is subscribed: poll more often.
    watched: Arc<AtomicBool>,
    last: Option<Vec<(i64, bool)>>,
    next_at: Instant,
    backoff: Duration,
    /// (watched, idle) poll intervals.
    every: (Duration, Duration),
    /// The live socket's state and its "poll now" kick.
    live: Option<(Arc<AtomicBool>, Arc<Notify>)>,
}

impl<A> PollingTransport<A> {
    pub fn new(client: Arc<Client<A>>, watched: Arc<AtomicBool>) -> Self {
        Self {
            client,
            watched,
            last: None,
            next_at: Instant::now(),
            backoff: Duration::ZERO,
            every: (POLL_WATCHED, POLL_IDLE),
            live: None,
        }
    }

    /// Polls at once on `kick`, and only every `POLL_LIVE` while `open`.
    pub fn with_live(mut self, open: Arc<AtomicBool>, kick: Arc<Notify>) -> Self {
        self.live = Some((open, kick));
        self
    }

    /// For tests: custom poll intervals.
    #[doc(hidden)]
    pub fn with_intervals(mut self, watched: Duration, idle: Duration) -> Self {
        self.every = (watched, idle);
        self
    }
}

impl<A: AuthProvider + 'static> Transport for PollingTransport<A> {
    async fn next(&mut self) -> Result<Vec<Notification>, ApiError> {
        loop {
            match &self.live {
                Some((_, kick)) => tokio::select! {
                    _ = sleep_until(self.next_at) => {}
                    _ = kick.notified() => {}
                },
                None => sleep_until(self.next_at).await,
            }
            match self.client.notifications().await {
                Ok(list) => {
                    self.backoff = Duration::ZERO;
                    let live = self
                        .live
                        .as_ref()
                        .is_some_and(|l| l.0.load(Ordering::Relaxed));
                    let every = if live {
                        POLL_LIVE
                    } else if self.watched.load(Ordering::Relaxed) {
                        self.every.0
                    } else {
                        self.every.1
                    };
                    self.next_at = Instant::now() + every;
                    let fingerprint: Vec<_> = list.iter().map(|n| (n.notify_id, n.seen)).collect();
                    if self.last.as_ref() != Some(&fingerprint) {
                        self.last = Some(fingerprint);
                        return Ok(list);
                    }
                }
                Err(e) => {
                    self.backoff = (self.backoff * 2).clamp(Duration::from_secs(5), BACKOFF_MAX);
                    self.next_at = Instant::now() + self.backoff;
                    return Err(e);
                }
            }
        }
    }
}

/// Stores a fetched notification list.
pub fn store_notifications(
    store: &mut Store,
    acct: &Account,
    list: &[Notification],
) -> Result<(), solidified_store::Error> {
    let rows: Vec<NotificationRow> = list
        .iter()
        .map(|n| NotificationRow {
            notify_id: n.notify_id,
            name: n.name.clone(),
            url: n.url.clone(),
            photo: n.photo.clone(),
            when: n.when.clone(),
            message: n.message.clone(),
            link: n.notify_link.clone(),
            b64mid: n.b64mid.clone(),
            seen: n.seen,
        })
        .collect();
    store.upsert_notifications(acct, &rows)
}
