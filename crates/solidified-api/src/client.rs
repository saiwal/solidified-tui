use std::time::Duration;

use reqwest::Method;
use reqwest::header::RETRY_AFTER;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::auth::{AuthProvider, Hub};
use crate::error::{ApiError, classify};
use crate::models::{
    ChatPage, ChatRoom, Connection, Item, LiveToken, Notification, Page, PageMeta, ServerDraft,
    Viewer,
};

/// The HTTP client every process should share: rustls, bounded timeouts.
pub fn http_client() -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .user_agent(concat!("solidified-tui/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| ApiError::Invalid(e.to_string()))
}

/// Stream order (`Concerns/StreamOrdering.php:66`).
#[derive(Debug, Clone, Copy)]
pub enum Order {
    Created,
    /// Threads by last activity; what sync uses (SYNC-DESIGN A1).
    Commented,
}

impl Order {
    fn as_str(self) -> &'static str {
        match self {
            Order::Created => "created",
            Order::Commented => "commented",
        }
    }
}

/// Typed access to one account's `/spa/*` API.
pub struct Client<A> {
    http: reqwest::Client,
    hub: Hub,
    auth: A,
}

impl<A: AuthProvider> Client<A> {
    pub fn new(http: reqwest::Client, hub: Hub, auth: A) -> Self {
        Self { http, hub, auth }
    }

    pub fn auth(&self) -> &A {
        &self.auth
    }

    pub fn hub(&self) -> &Hub {
        &self.hub
    }

    /// Sends a request, re-authenticating once on 401 and refreshing the CSRF
    /// token once on a CSRF 403. Both are rejected before the server acts, so the
    /// retry is safe for non-idempotent writes too.
    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ApiError> {
        self.request_with_key(method, path, body, None).await
    }

    /// Like `request`, sending `Idempotency-Key` when given. The server ignores it
    /// today (SERVER-GAPS G2); it costs nothing and protects as soon as G2 lands.
    async fn request_with_key(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> Result<Value, ApiError> {
        let write = method != Method::GET;
        let (mut reauthed, mut new_csrf) = (false, false);
        loop {
            let mut rb = self
                .http
                .request(method.clone(), self.hub.url(path))
                .headers(self.auth.headers(write).await?);
            if let Some(b) = body {
                rb = rb.json(b);
            }
            if let Some(k) = idempotency_key {
                rb = rb.header("idempotency-key", k);
            }
            let resp = rb.send().await.map_err(ApiError::from_reqwest)?;
            self.auth.observe(resp.headers());
            let status = resp.status();
            let retry_after = resp
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok()?.parse().ok());
            let bytes = resp.bytes().await.map_err(ApiError::from_reqwest)?;
            match classify(status, retry_after, &bytes) {
                Err(ApiError::Auth(_)) if !reauthed => {
                    reauthed = true;
                    self.auth.refresh().await?;
                }
                Err(ApiError::Csrf) if write && !new_csrf => {
                    new_csrf = true;
                    self.auth.csrf_rejected();
                }
                r => return r,
            }
        }
    }

    /// The shared HTTP client, for protocols this crate doesn't model (WebDAV).
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Session headers for a raw request to this hub (no CSRF: not a /spa write).
    pub async fn session_headers(&self) -> Result<reqwest::header::HeaderMap, ApiError> {
        self.auth.headers(false).await
    }

    /// Lets the auth provider see a raw response's headers (cookie updates).
    pub fn observe(&self, headers: &reqwest::header::HeaderMap) {
        self.auth.observe(headers);
    }

    /// Re-establishes the session after a raw request got a 401.
    pub async fn reauth(&self) -> Result<(), ApiError> {
        self.auth.refresh().await
    }

    /// `GET /spa/nav` → the logged-in viewer (`uid == 0` when not logged in).
    pub async fn viewer(&self) -> Result<Viewer, ApiError> {
        let v = self.request(Method::GET, "/spa/nav", None).await?;
        field(v, "/data/viewer")
    }

    /// `GET /spa/nav` → its `data` as-is (viewer, pinned/featured apps, banner):
    /// the TUI's nav column mirrors it.
    pub async fn nav(&self) -> Result<Value, ApiError> {
        let v = self.request(Method::GET, "/spa/nav", None).await?;
        field(v, "/data")
    }

    /// `GET /spa/pconfig` → the channel's SPA preferences (`data.spa`: the
    /// widget layout as a JSON string, `post_mode`, `composer_mode`, …).
    pub async fn spa_prefs(&self) -> Result<Value, ApiError> {
        let v = self.request(Method::GET, "/spa/pconfig", None).await?;
        field(v, "/data/spa")
    }

    /// `GET /spa/pconfig` → `data.hash`: our channel's xchan hash, the same on
    /// every clone (`Handlers/Pconfig.php`). Names the live `user:` topic.
    pub async fn channel_hash(&self) -> Result<String, ApiError> {
        let v = self.request(Method::GET, "/spa/pconfig", None).await?;
        field(v, "/data/hash")
    }

    /// `POST /spa/live/token {topics}` (`Handlers/Live.php`): a 60-second token
    /// for the topics we may join (others are dropped). `None` when the hub has
    /// no live layer: `data: null` (switched off, or no sidecar), or a 404 from a
    /// hub that predates it. Spec: hubzilla-spa `3-data/live-protocol.md`.
    pub async fn live_token(&self, topics: &[String]) -> Result<Option<LiveToken>, ApiError> {
        match self
            .request(
                Method::POST,
                "/spa/live/token",
                Some(&json!({ "topics": topics })),
            )
            .await
        {
            Ok(v) => field(v, "/data"),
            Err(ApiError::Rejected { status: 404, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `GET <path>` → its `data` as-is, for read-only documents the caller
    /// shows without a typed model (widget data). `path` starts with `/spa/`.
    /// The whole answer, `{data, meta}`, for lists whose `meta` matters.
    pub async fn get_envelope(&self, path: &str) -> Result<Value, ApiError> {
        self.request(Method::GET, path, None).await
    }

    pub async fn get_data(&self, path: &str) -> Result<Value, ApiError> {
        let v = self.request(Method::GET, path, None).await?;
        field(v, "/data")
    }

    /// `POST /spa/settings/<section>` with a partial body (`Handlers/Settings.php`
    /// post: every section sets only the keys it is sent). Idempotent.
    pub async fn post_settings(&self, section: &str, body: &Value) -> Result<(), ApiError> {
        if section.is_empty() || !section.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return Err(ApiError::Rejected {
                status: 400,
                message: format!("bad settings section {section:?}"),
            });
        }
        self.request(
            Method::POST,
            &format!("/spa/settings/{section}"),
            Some(body),
        )
        .await
        .map(drop)
    }

    /// `POST /spa/manage {set_default}` (`Handlers/Manage.php` setDefaultChannel):
    /// the account's default channel; 404 for a channel not on this account.
    /// Idempotent.
    pub async fn manage_set_default(&self, channel_id: i64) -> Result<(), ApiError> {
        let body = json!({ "set_default": channel_id });
        self.request(Method::POST, "/spa/manage", Some(&body))
            .await
            .map(drop)
    }

    /// `POST /spa/widget-layout {"layout": …}` (`Handlers/WidgetLayout.php`):
    /// replaces the whole shared layout; `Null` clears it. Idempotent.
    pub async fn save_widget_layout(&self, layout: &Value) -> Result<(), ApiError> {
        let body = json!({ "layout": layout });
        self.request(Method::POST, "/spa/widget-layout", Some(&body))
            .await
            .map(drop)
    }

    /// `GET /spa/jellyfin-nowplaying` (own channel, `Handlers/JellyfinNowPlaying.php`)
    /// → who sees "now playing" on the profile: off|self|connections|public.
    pub async fn np_audience(&self) -> Result<String, ApiError> {
        let v = self
            .request(Method::GET, "/spa/jellyfin-nowplaying", None)
            .await?;
        Ok(field::<String>(v, "/data/audience").unwrap_or_else(|_| "off".into()))
    }

    /// `POST /spa/jellyfin-nowplaying {audience}`. Idempotent.
    pub async fn set_np_audience(&self, audience: &str) -> Result<(), ApiError> {
        let body = json!({ "audience": audience });
        self.request(Method::POST, "/spa/jellyfin-nowplaying", Some(&body))
            .await
            .map(drop)
    }

    /// `POST /spa/jellyfin-nowplaying {track: {title, artist, album, cover}|null, paused}`:
    /// the profile's "now playing". The hub ignores it while the audience is off
    /// and treats a state older than 20 minutes as stale (heartbeat).
    pub async fn push_now_playing(
        &self,
        track: Option<&Value>,
        paused: bool,
    ) -> Result<(), ApiError> {
        let body = json!({ "track": track, "paused": paused });
        self.request(Method::POST, "/spa/jellyfin-nowplaying", Some(&body))
            .await
            .map(drop)
    }

    /// `GET /spa/saved-searches` → `[{id, label, params}]` as-is.
    pub async fn saved_searches(&self) -> Result<Value, ApiError> {
        let v = self
            .request(Method::GET, "/spa/saved-searches", None)
            .await?;
        field(v, "/data")
    }

    /// `GET /spa/network`: one page of thread roots (comments are fetched per thread).
    pub async fn network(&self, start: u32, order: Order) -> Result<Page<Item>, ApiError> {
        self.stream_page(start, order, "").await
    }

    /// `GET /spa/network?dm=1`: direct messages only (`item_private = 2`), which
    /// the plain stream fences out (`Concerns/StreamFilters.php`, privacy fence).
    pub async fn direct(&self, start: u32, order: Order) -> Result<Page<Item>, ApiError> {
        self.stream_page(start, order, "&dm=1").await
    }

    /// `GET /spa/network?…&<query>`: the stream through the web's filter
    /// params (`Concerns/StreamFilters.php`); `query` is already encoded.
    pub async fn network_filtered(
        &self,
        start: u32,
        order: Order,
        query: &str,
    ) -> Result<Page<Item>, ApiError> {
        self.stream_page(start, order, &format!("&{query}")).await
    }

    /// `GET /spa/channel/:nick`: one page of the channel's wall (thread tops,
    /// `Handlers/Channel.php`). On the base view's first page the pinned posts
    /// come as `meta.pinned` and are left out of `data`; they go first here.
    pub async fn channel(
        &self,
        nick: &str,
        start: u32,
        order: Order,
    ) -> Result<Page<Item>, ApiError> {
        let path = format!(
            "/spa/channel/{}?order={}&start={start}",
            nick_seg(nick)?,
            order.as_str()
        );
        self.page(&path).await
    }

    async fn stream_page(
        &self,
        start: u32,
        order: Order,
        extra: &str,
    ) -> Result<Page<Item>, ApiError> {
        self.page(&format!(
            "/spa/network?order={}&start={start}{extra}",
            order.as_str()
        ))
        .await
    }

    /// `GET /spa/pubstream?page=N&limit=20`: the hub's public stream, thread
    /// tops only (`Handlers/Pubstream.php`; `{posts, page, has_more}` instead
    /// of the paged envelope). Pages count from 1; `start` is the offset.
    pub async fn pubstream(&self, start: u32) -> Result<Page<Item>, ApiError> {
        const LIMIT: u32 = 20;
        let path = format!("/spa/pubstream?page={}&limit={LIMIT}", start / LIMIT + 1);
        let v = self.get_data(&path).await?;
        let raw: Vec<Value> = field(v.clone(), "/posts")?;
        let items: Vec<Item> = raw.into_iter().map(item_from).collect::<Result<_, _>>()?;
        let meta = PageMeta {
            offset: start,
            limit: LIMIT,
            root_count: items.len() as u32,
            has_more: v["has_more"].as_bool().unwrap_or(false),
        };
        Ok(Page { items, meta })
    }

    async fn page(&self, path: &str) -> Result<Page<Item>, ApiError> {
        let v = self.request(Method::GET, path, None).await?;
        let meta: PageMeta = field(v.clone(), "/meta")?;
        let pinned: Vec<Value> = field(v.clone(), "/meta/pinned").unwrap_or_default();
        let raw: Vec<Value> = field(v, "/data")?;
        let items = pinned
            .into_iter()
            .chain(raw)
            .map(item_from)
            .collect::<Result<_, _>>()?;
        Ok(Page { items, meta })
    }

    /// `GET /spa/item/:uuid` (bare `{"item": …}`).
    pub async fn item(&self, uuid: &str) -> Result<Item, ApiError> {
        let v = self
            .request(Method::GET, &format!("/spa/item/{}", item_id(uuid)?), None)
            .await?;
        item_from(field(v, "/item")?)
    }

    /// `GET /spa/{articles|cards}/:nick?uuid=`: an article or card and all
    /// its comments (`ItemCollection.php` getSingle, `{article|card,
    /// comments}`). The item routes answer "Item not found" for the item and
    /// leave its comments out (SERVER-GAPS G13).
    pub async fn collection_thread(
        &self,
        plural: &str,
        nick: &str,
        uuid: &str,
    ) -> Result<(Item, Vec<Item>), ApiError> {
        let one = match plural {
            "articles" => "article",
            "cards" => "card",
            _ => return Err(ApiError::Invalid(format!("not a collection: {plural:?}"))),
        };
        let path = format!("/spa/{plural}/{}?uuid={}", nick_seg(nick)?, item_id(uuid)?);
        let v = self.get_data(&path).await?;
        let comments: Vec<Value> = field(v.clone(), "/comments").unwrap_or_default();
        Ok((
            item_from(field(v, &format!("/{one}"))?)?,
            comments
                .into_iter()
                .map(item_from)
                .collect::<Result<_, _>>()?,
        ))
    }

    /// `GET /spa/item/:uuid/comments`: every comment of a thread, flat
    /// (nest via `thr_parent` → `mid`).
    pub async fn comments(&self, uuid: &str) -> Result<Vec<Item>, ApiError> {
        let path = format!("/spa/item/{}/comments", item_id(uuid)?);
        let v = self.request(Method::GET, &path, None).await?;
        let raw: Vec<Value> = field(v, "/comments")?;
        raw.into_iter().map(item_from).collect()
    }

    /// `GET /spa/notifications`: the newest 50 notifications, unseen first. No side effects.
    pub async fn notifications(&self) -> Result<Vec<Notification>, ApiError> {
        let v = self
            .request(Method::GET, "/spa/notifications", None)
            .await?;
        field(v, "/data")
    }

    /// `GET /spa/notify/:id`: marks the notification seen, together with others
    /// about the same post (`Handlers/Notify.php:40-47`). Idempotent.
    pub async fn mark_notification_seen(&self, notify_id: i64) -> Result<(), ApiError> {
        self.request(Method::GET, &format!("/spa/notify/{notify_id}"), None)
            .await
            .map(drop)
    }

    /// `POST /spa/notifications/markread {"keys":["notify"]}`: all notifications seen.
    pub async fn mark_all_notifications_seen(&self) -> Result<(), ApiError> {
        let body = json!({"keys": ["notify"]});
        self.request(Method::POST, "/spa/notifications/markread", Some(&body))
            .await
            .map(drop)
    }

    /// Downloads an image, streaming it into `sink`, at most `max` bytes.
    ///
    /// The session (cookies) is sent only when `url` is on this hub: hub photos
    /// can be permission-protected, and third-party hosts must never see it.
    /// Returns the Content-Type. Non-images and oversized files are `Rejected`.
    pub async fn fetch_media(
        &self,
        url: &str,
        max: u64,
        mut sink: impl FnMut(&[u8]) -> std::io::Result<()>,
    ) -> Result<String, ApiError> {
        let on_hub = url
            .strip_prefix(self.hub.as_str())
            .is_some_and(|rest| rest.starts_with('/'));
        let mut rb = self.http.get(url);
        if on_hub {
            rb = rb.headers(self.auth.headers(false).await?);
        }
        let mut resp = rb.send().await.map_err(ApiError::from_reqwest)?;
        if on_hub {
            self.auth.observe(resp.headers());
        }
        let status = resp.status();
        if !status.is_success() {
            return Err(classify(status, None, b"").expect_err("non-success status"));
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let rejected = |message: String| ApiError::Rejected {
            status: status.as_u16(),
            message,
        };
        if !ctype.starts_with("image/") {
            return Err(rejected(format!("not an image: {ctype:?}")));
        }
        if resp.content_length().is_some_and(|n| n > max) {
            return Err(rejected(format!("larger than {max} bytes")));
        }
        let mut got = 0u64;
        while let Some(chunk) = resp.chunk().await.map_err(ApiError::from_reqwest)? {
            got += chunk.len() as u64;
            if got > max {
                return Err(rejected(format!("larger than {max} bytes")));
            }
            sink(&chunk).map_err(|e| ApiError::Invalid(format!("writing download: {e}")))?;
        }
        Ok(ctype)
    }

    /// `GET /spa/connections?filter=all`: every connection, all pages.
    pub async fn connections(&self) -> Result<Vec<Connection>, ApiError> {
        const PAGE: usize = 200; // the handler's maximum
        let mut out: Vec<Connection> = Vec::new();
        loop {
            let path = format!(
                "/spa/connections?filter=all&limit={PAGE}&start={}",
                out.len()
            );
            let v = self.request(Method::GET, &path, None).await?;
            let page: Vec<Connection> = field(v, "/data")?;
            let n = page.len();
            out.extend(page);
            if n < PAGE {
                return Ok(out);
            }
        }
    }

    /// `POST /spa/connections/connect {url}` (address or URL) → the new or
    /// existing connection's id: a repeat returns the same one (verified), so
    /// it's safe to retry.
    pub async fn connect(&self, address: &str) -> Result<i64, ApiError> {
        let v = self
            .request(
                Method::POST,
                "/spa/connections/connect",
                Some(&json!({ "url": address })),
            )
            .await?;
        field(v, "/data/abook_id")
    }

    /// `GET /spa/search?url=` (`Handlers/Search.php`): fetches a post from
    /// another hub (zot or ActivityPub) with its thread, stores it on our hub
    /// and returns its uuid. https only, as the hub requires; read it back
    /// with `item`/the thread pull. Not idempotent in effect, but a repeat
    /// finds the stored row and answers the same uuid.
    pub async fn import_url(&self, url: &str) -> Result<String, ApiError> {
        if !url.starts_with("https://") {
            return Err(ApiError::Invalid("A valid https:// URL is required".into()));
        }
        let v = self
            .request(
                Method::GET,
                &format!("/spa/search?url={}", query_escape(url)),
                None,
            )
            .await?;
        field(v, "/data/uuid")
    }

    /// `POST /spa/connections/:id/approve`. Already approved (409 "not pending")
    /// counts as done.
    pub async fn approve_connection(&self, id: i64) -> Result<(), ApiError> {
        match self
            .request(
                Method::POST,
                &format!("/spa/connections/{id}/approve"),
                Some(&json!({})),
            )
            .await
        {
            Ok(_) | Err(ApiError::Rejected { status: 409, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `GET /spa/chat/:nick`: a channel's rooms. A channel without the
    /// Chatrooms app answers 403 "Chatrooms app not installed".
    pub async fn chat_rooms(&self, nick: &str) -> Result<Vec<ChatRoom>, ApiError> {
        let v = self
            .request(Method::GET, &format!("/spa/chat/{}", nick_seg(nick)?), None)
            .await?;
        field(v, "/data/rooms")
    }

    /// `POST /spa/chat/:nick/:room/messages {after_id?, since?, limit}`: the
    /// newest messages, or those after `after_id` (exact; hubs since 2026-12-15)
    /// or, on older hubs, strictly after `since` (1-second resolution: callers
    /// pass a second earlier and dedupe by id). The hub prefers `after_id`.
    /// A read, no CSRF needed.
    pub async fn chat_messages(
        &self,
        nick: &str,
        room: i64,
        since: Option<&str>,
        after_id: Option<i64>,
    ) -> Result<ChatPage, ApiError> {
        let mut body = json!({ "limit": 100 });
        if let Some(s) = since {
            body["since"] = json!(s);
        }
        if let Some(id) = after_id {
            body["after_id"] = json!(id);
        }
        let path = format!("/spa/chat/{}/{room}/messages", nick_seg(nick)?);
        let v = self.request(Method::POST, &path, Some(&body)).await?;
        field(v, "/data")
    }

    /// `POST /spa/chat/:nick/:room/send {body}`. Not idempotent: the outbox
    /// looks for it before any resend.
    pub async fn chat_send(
        &self,
        nick: &str,
        room: i64,
        body: &str,
        key: &str,
    ) -> Result<(), ApiError> {
        let path = format!("/spa/chat/{}/{room}/send", nick_seg(nick)?);
        self.request_with_key(
            Method::POST,
            &path,
            Some(&json!({ "body": body })),
            Some(key),
        )
        .await
        .map(drop)
    }

    /// `POST /spa/chat/:nick/:room/join|leave`: presence ("online" while in).
    pub async fn chat_presence(&self, nick: &str, room: i64, join: bool) -> Result<(), ApiError> {
        let action = if join { "join" } else { "leave" };
        let path = format!("/spa/chat/{}/{room}/{action}", nick_seg(nick)?);
        self.request(Method::POST, &path, Some(&json!({})))
            .await
            .map(drop)
    }

    /// `POST /spa/cal` (`Handlers/Cal.php`): a new channel-calendar event from
    /// `{title, start, end?, allDay, nofinish, location, description, timezone,
    /// categories}` → its id. Not idempotent.
    pub async fn event_create(&self, ev: &Value) -> Result<i64, ApiError> {
        let v = self.request(Method::POST, "/spa/cal", Some(ev)).await?;
        field(v, "/data/id")
    }

    /// `POST /spa/cal/:id/edit`: replaces the event's fields. Idempotent.
    pub async fn event_edit(&self, id: i64, ev: &Value) -> Result<(), ApiError> {
        self.request(Method::POST, &format!("/spa/cal/{id}/edit"), Some(ev))
            .await
            .map(drop)
    }

    /// `POST /spa/cal/:id/delete`. Already gone (404) counts as done.
    pub async fn event_delete(&self, id: i64) -> Result<(), ApiError> {
        match self
            .request(
                Method::POST,
                &format!("/spa/cal/{id}/delete"),
                Some(&json!({})),
            )
            .await
        {
            Ok(_) | Err(ApiError::Rejected { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `POST /spa/notes {body, mimetype, category}` (`Handlers/Notes.php`): a
    /// private notepad note; `category` is its notebooks, comma-separated.
    /// Not idempotent.
    pub async fn note_create(&self, body: &str, category: &str) -> Result<(), ApiError> {
        let b = json!({"body": body, "mimetype": "text/bbcode", "category": category});
        self.request(Method::POST, "/spa/notes", Some(&b))
            .await
            .map(drop)
    }

    /// `POST /spa/item/:uuid/edit` with a new body, title and summary
    /// (`Handlers/Item.php` editItem, which serves notes, articles and cards
    /// alike). It keeps the item's ACL, slug, series/deck and language, and
    /// its categories unless `category` is given (then authoritative: "" drops
    /// them all). Idempotent.
    pub async fn item_edit(
        &self,
        uuid: &str,
        body: &str,
        title: &str,
        summary: &str,
        category: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut b =
            json!({"body": body, "title": title, "summary": summary, "mimetype": "text/bbcode"});
        if let Some(c) = category {
            b["category"] = c.into();
        }
        let path = format!("/spa/item/{}/edit", item_id(uuid)?);
        self.request(Method::POST, &path, Some(&b)).await.map(drop)
    }

    /// `POST /spa/{articles|cards}/:nick` without `post_id`: a new article or
    /// card (`Handlers/Articles.php`, `Cards.php` post). `page` is the request
    /// body as the web's composers build it. Not idempotent. A webpage goes
    /// the same way with `action: "create"` and `nick` in the body
    /// (`Handlers/Webpages.php` post reads both from there).
    pub async fn collection_create(
        &self,
        plural: &str,
        nick: &str,
        page: &Value,
    ) -> Result<(), ApiError> {
        if !matches!(plural, "articles" | "cards" | "webpages") {
            return Err(ApiError::Invalid(format!("not a collection: {plural:?}")));
        }
        let path = format!("/spa/{plural}/{}", nick_seg(nick)?);
        self.request(Method::POST, &path, Some(page))
            .await
            .map(drop)
    }

    /// `POST /spa/wiki/:nick/:wiki/:page {content}`: saves (or creates) a
    /// page in the wiki's own format (`Handlers/Wiki.php` post; `mime_type`
    /// left out). Names are url names (`wiki_name_encode`). Idempotent.
    pub async fn wiki_save(
        &self,
        nick: &str,
        wiki: &str,
        page: &str,
        content: &str,
        commit_msg: &str,
    ) -> Result<(), ApiError> {
        let path = format!(
            "/spa/wiki/{}/{}/{}",
            nick_seg(nick)?,
            wiki_seg(wiki)?,
            wiki_seg(page)?
        );
        let mut b = json!({"content": content});
        if !commit_msg.is_empty() {
            b["commit_msg"] = commit_msg.into();
        }
        self.request(Method::POST, &path, Some(&b)).await.map(drop)
    }

    /// `DELETE /spa/wiki/:nick/:wiki/:page`. A wiki already gone counts as done.
    pub async fn wiki_delete(&self, nick: &str, wiki: &str, page: &str) -> Result<(), ApiError> {
        let path = format!(
            "/spa/wiki/{}/{}/{}",
            nick_seg(nick)?,
            wiki_seg(wiki)?,
            wiki_seg(page)?
        );
        match self.request(Method::DELETE, &path, Some(&json!({}))).await {
            Ok(_) | Err(ApiError::Rejected { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `POST /spa/wiki/:nick {name}`: a new wiki with its Home page, in the
    /// hub's default format (BBCode) and the channel's default audience
    /// (no ACL sent: `AccessList($owner)`). Not idempotent.
    pub async fn wiki_create(&self, nick: &str, name: &str) -> Result<(), ApiError> {
        let path = format!("/spa/wiki/{}", nick_seg(nick)?);
        let b = json!({"name": name});
        self.request(Method::POST, &path, Some(&b)).await.map(drop)
    }

    /// `POST /spa/photos/:nick/image/:id/{title|description}` with that field
    /// (`Handlers/Photos.php` updateTitle / updateDescription). Idempotent.
    pub async fn photo_set(
        &self,
        nick: &str,
        id: &str,
        field: &str,
        value: &str,
    ) -> Result<(), ApiError> {
        if !matches!(field, "title" | "description") {
            return Err(ApiError::Invalid(format!("not a photo field: {field:?}")));
        }
        let path = format!(
            "/spa/photos/{}/image/{}/{field}",
            nick_seg(nick)?,
            photo_id(id)?
        );
        let b = json!({ field: value });
        self.request(Method::POST, &path, Some(&b)).await.map(drop)
    }

    /// `DELETE /spa/photos/:nick/image/:id` (all its sizes and its file).
    /// Already gone (404) counts as done.
    pub async fn photo_delete(&self, nick: &str, id: &str) -> Result<(), ApiError> {
        let path = format!("/spa/photos/{}/image/{}", nick_seg(nick)?, photo_id(id)?);
        match self.request(Method::DELETE, &path, Some(&json!({}))).await {
            Ok(_) | Err(ApiError::Rejected { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `POST /spa/bookmarks {url, title, menu_id?}` (`Handlers/Bookmarks.php`
    /// createBookmark → core's `bookmark_add`, which skips a link already in
    /// that folder, so a resend is harmless).
    pub async fn bookmark_add(&self, b: &Value) -> Result<(), ApiError> {
        self.request(Method::POST, "/spa/bookmarks", Some(b))
            .await
            .map(drop)
    }

    /// `target` is a bookmark's item id (`POST /spa/bookmarks/:id {title?, url?}`)
    /// or `folder/<menu id>` (`POST /spa/bookmarks/folder {menu_id, name}`: a
    /// rename; 409 when the channel already has a menu of that name).
    pub async fn bookmark_edit(&self, target: &str, body: &Value) -> Result<(), ApiError> {
        let (path, b) = match bookmark_target(target)? {
            (true, id) => {
                let name = body["name"].as_str().unwrap_or("");
                let b = json!({"menu_id": id, "name": name, "desc": name});
                ("/spa/bookmarks/folder".to_owned(), b)
            }
            (false, id) => (format!("/spa/bookmarks/{id}"), body.clone()),
        };
        self.request(Method::POST, &path, Some(&b)).await.map(drop)
    }

    /// `DELETE /spa/bookmarks/:id`, or `/spa/bookmarks/folder/:menu_id` (the
    /// folder and its items) for `folder/<menu id>`. 404 counts as done.
    pub async fn bookmark_delete(&self, target: &str) -> Result<(), ApiError> {
        let path = match bookmark_target(target)? {
            (true, id) => format!("/spa/bookmarks/folder/{id}"),
            (false, id) => format!("/spa/bookmarks/{id}"),
        };
        match self.request(Method::DELETE, &path, Some(&json!({}))).await {
            Ok(_) | Err(ApiError::Rejected { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `POST /spa/saved-searches {label, params}` (`Handlers/SavedSearches.php`).
    /// A search with that label already saved (409) counts as done.
    pub async fn saved_search_add(&self, label: &str, params: &Value) -> Result<(), ApiError> {
        let b = json!({"label": label, "params": params});
        match self
            .request(Method::POST, "/spa/saved-searches", Some(&b))
            .await
        {
            Ok(_) | Err(ApiError::Rejected { status: 409, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `GET /spa/drafts?type=…` (`Handlers/Drafts.php` get): the channel's
    /// drafts whose scope starts with one of `types`, newest first.
    pub async fn drafts(&self, types: &str) -> Result<Vec<ServerDraft>, ApiError> {
        let v = self
            .request(Method::GET, &format!("/spa/drafts?type={types}"), None)
            .await?;
        field(v, "/data")
    }

    /// `POST /spa/drafts` (`mid` None, creates; not idempotent) or
    /// `/spa/drafts/update` (sets the fields sent, keeps the rest: summary,
    /// slug, category, and `extra` when it is `None`). Returns the draft's mid.
    /// `summary`, `slug` and `category` keys in `extra` go as the draft's own
    /// fields (`Handlers/Drafts.php`), not inside `extra`.
    /// An update of a draft the hub no longer has is `Rejected { status: 404 }`.
    pub async fn draft_save(
        &self,
        mid: Option<&str>,
        scope: &str,
        title: &str,
        body: &str,
        extra: Option<&Value>,
    ) -> Result<String, ApiError> {
        let mut b = json!({"scope": scope, "title": title, "body": body});
        if let Some(m) = mid {
            b["mid"] = json!(m);
        } else {
            b["mimetype"] = json!("text/bbcode");
        }
        if let Some(x) = extra {
            let mut x = x.clone();
            if let Some(o) = x.as_object_mut() {
                // Local file paths (the terminal's attachments) stay local.
                o.remove("files");
                for k in ["summary", "slug", "category"] {
                    if let Some(v) = o.remove(k) {
                        b[k] = v;
                    }
                }
            }
            b["extra"] = x;
        }
        let path = if mid.is_some() {
            "/spa/drafts/update"
        } else {
            "/spa/drafts"
        };
        let v = self.request(Method::POST, path, Some(&b)).await?;
        field(v, "/data/mid")
    }

    /// `POST /spa/drafts/delete {mid}` (a hard delete). Already gone counts as done.
    /// A write to one of the SPA API's own routes (`/spa/...`), for the pages
    /// whose writes need nothing more than method, path and JSON body (the
    /// outbox kinds `hub_write` / `hub_create`). Only POST and DELETE: the
    /// router maps the verb to the handler method (`Router.php`).
    pub async fn hub_write(
        &self,
        method: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value, ApiError> {
        let method = match method {
            "POST" => Method::POST,
            "DELETE" => Method::DELETE,
            m => return Err(ApiError::Invalid(format!("unsupported method {m}"))),
        };
        if !path.starts_with("/spa/") || path.contains("..") {
            return Err(ApiError::Invalid(format!("not an SPA route: {path}")));
        }
        self.request(method, path, Some(body)).await
    }

    /// `POST /spa/moderate/:id/(approve|drop)` (`Handlers/Moderate.php`): a
    /// 404 means it was already handled (approved or dropped), so it's done.
    pub async fn moderate(&self, iid: i64, approve: bool) -> Result<(), ApiError> {
        let what = if approve { "approve" } else { "drop" };
        match self
            .request(
                Method::POST,
                &format!("/spa/moderate/{iid}/{what}"),
                Some(&json!({})),
            )
            .await
        {
            Ok(_) | Err(ApiError::Rejected { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub async fn draft_delete(&self, mid: &str) -> Result<(), ApiError> {
        let b = json!({ "mid": mid });
        match self
            .request(Method::POST, "/spa/drafts/delete", Some(&b))
            .await
        {
            Ok(_) | Err(ApiError::Rejected { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `DELETE /spa/saved-searches/:id`. Idempotent.
    pub async fn saved_search_delete(&self, id: i64) -> Result<(), ApiError> {
        let path = format!("/spa/saved-searches/{id}");
        self.request(Method::DELETE, &path, Some(&json!({})))
            .await
            .map(drop)
    }

    /// `POST /spa/item/:uuid/delete`. Already gone counts as done (the hub
    /// answers `{"error": "Item not found"}` with HTTP 200).
    pub async fn item_delete(&self, uuid: &str) -> Result<(), ApiError> {
        let path = format!("/spa/item/{}/delete", item_id(uuid)?);
        match self.request(Method::POST, &path, Some(&json!({}))).await {
            Ok(_) => Ok(()),
            Err(ApiError::Rejected { message, .. }) if message == "Item not found" => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `GET /spa/tasks[?all=1]` → the task list as-is (`Handlers/Tasks.php`).
    pub async fn tasks(&self, all: bool) -> Result<Value, ApiError> {
        let path = if all {
            "/spa/tasks?all=1"
        } else {
            "/spa/tasks"
        };
        self.get_data(path).await
    }

    /// `POST /spa/tasks {summary, due?}`. Not idempotent.
    pub async fn task_create(&self, task: &Value) -> Result<(), ApiError> {
        self.request(Method::POST, "/spa/tasks", Some(task))
            .await
            .map(drop)
    }

    /// `POST /spa/tasks/complete` with a task ref (`{source, id}` or
    /// `{source, calendarId, uri}`): toggles it → whether it is now done.
    pub async fn task_toggle(&self, task_ref: &Value) -> Result<bool, ApiError> {
        let v = self
            .request(Method::POST, "/spa/tasks/complete", Some(task_ref))
            .await?;
        field(v, "/data/done")
    }

    /// `POST /spa/item`: a new top-level BBCode post on the account's own wall.
    /// `opts`: more request fields (the web `PostComposer`'s audience,
    /// summary, category, expire, location, delayed `created`, nocomment,
    /// local_only, poll_*; `Handlers/Item.php` createPost), merged in.
    pub async fn create_post(
        &self,
        title: &str,
        body: &str,
        opts: &Value,
        key: &str,
    ) -> Result<Item, ApiError> {
        let mut req = json!({"title": title, "body": body, "mimetype": "text/bbcode"});
        if let Some(o) = opts.as_object() {
            req.as_object_mut()
                .expect("an object")
                .extend(o.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        let v = self
            .request_with_key(Method::POST, "/spa/item", Some(&req), Some(key))
            .await?;
        item_from(field(v, "/data/post")?)
    }

    /// `POST /wall_attach/<nick>` (core's `Module/Wall_attach.php`, not
    /// `/spa`; the web's `wallAttach`): uploads one file into the channel's
    /// storage, visible to the channel only until a post that carries it is
    /// saved (`fix_attached_permissions` then gives it the post's ACL).
    /// Returns core's BBCode for it: `[zrl…][zmg…]` for a photo, else
    /// `[attachment]hash,rev[/attachment]` (after a player tag for media).
    /// Not idempotent: each call stores another copy.
    pub async fn wall_attach(
        &self,
        nick: &str,
        name: &str,
        file: impl Into<reqwest::Body>,
        len: u64,
    ) -> Result<String, ApiError> {
        let part = reqwest::multipart::Part::stream_with_length(file.into(), len)
            .file_name(name.to_owned());
        let form = reqwest::multipart::Form::new().part("userfile", part);
        let resp = self
            .http
            .post(self.hub.url(&format!("/wall_attach/{nick}")))
            .headers(self.auth.headers(false).await?)
            .multipart(form)
            .send()
            .await
            .map_err(ApiError::from_reqwest)?;
        self.auth.observe(resp.headers());
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(ApiError::from_reqwest)?;
        // Core answers a refusal (no permission, over quota, too large) with
        // an empty 200 (`killme()`), so no message is a refusal.
        let v = if status.is_success() && bytes.trim_ascii().is_empty() {
            Value::Null
        } else {
            classify(status, None, &bytes)?
        };
        match v["message"].as_str() {
            Some(m) if !m.trim().is_empty() => Ok(m.trim().to_owned()),
            _ => Err(ApiError::Rejected {
                status: status.as_u16(),
                message: format!("the hub refused {name:?} (storage permission, quota or size)"),
            }),
        }
    }

    /// `POST /spa/item` with only `contact_allow`: a new direct message
    /// (`Handlers/Item.php` coreAclFields "custom"; core stores a post whose
    /// ACL is people only as `item_private = 2`, as the web's `NewDmPane`).
    pub async fn create_dm(
        &self,
        to: &[String],
        title: &str,
        body: &str,
        extra: Option<&Value>,
        key: &str,
    ) -> Result<Item, ApiError> {
        let mut req = json!({"title": title, "body": body, "mimetype": "text/bbcode",
            "scope": "custom", "contact_allow": to, "group_allow": [],
            "contact_deny": [], "group_deny": []});
        // A scheduled one: `created` + `delayed` (`DMComposer.tsx`).
        if let (Some(o), Some(e)) = (req.as_object_mut(), extra.and_then(Value::as_object)) {
            for k in ["created", "delayed"] {
                if let Some(v) = e.get(k) {
                    o.insert(k.into(), v.clone());
                }
            }
        }
        let v = self
            .request_with_key(Method::POST, "/spa/item", Some(&req), Some(key))
            .await?;
        item_from(field(v, "/data/post")?)
    }

    /// `GET /acl?type=m` (core's `Module/Acl.php`, not `/spa`): the
    /// connections that granted us `post_mail`, i.e. who a new DM can reach;
    /// the recipient's hub drops it silently for anyone else. As
    /// `[{name, xid, link, photo}]`, with core's urlencoding of `xid` undone.
    pub async fn dm_recipients(&self) -> Result<Value, ApiError> {
        self.acl("m").await
    }

    /// `GET /acl?count=500` (type ""): privacy groups (`type` "g", `xid` the
    /// group hash; profile groups `vp.…` too) and connections (`type` "c"),
    /// what the web's `AclPicker` offers. Same shape as `dm_recipients`
    /// plus `type`.
    pub async fn acl_entries(&self) -> Result<Value, ApiError> {
        self.acl("").await
    }

    async fn acl(&self, kind: &str) -> Result<Value, ApiError> {
        let v = self
            .request(Method::GET, &format!("/acl?type={kind}&count=500"), None)
            .await?;
        let list = v["items"].as_array().cloned().unwrap_or_default();
        Ok(Value::Array(
            list.into_iter()
                .filter(|c| (c["type"] == "c" || (kind.is_empty() && c["type"] == "g"))
                    && c["self"] != "abook-self")
                .map(|c| {
                    json!({"type": c["type"], "name": c["name"],
                           "xid": form_decode(c["xid"].as_str().unwrap_or("")),
                           // Groups carry a placeholder image path, not a photo.
                           "link": c["link"], "photo": if c["type"] == "g" { Value::Null } else { c["photo"].clone() }})
                })
                .collect(),
        ))
    }

    /// `POST /spa/item/:uuid/comment` → the new comment's `(uuid, mid)`.
    pub async fn comment(&self, parent: &str, body: &str, key: &str) -> Result<Created, ApiError> {
        let path = format!("/spa/item/{}/comment", item_id(parent)?);
        let req = json!({"body": body});
        let v = self
            .request_with_key(Method::POST, &path, Some(&req), Some(key))
            .await?;
        serde_json::from_value(v).map_err(|e| ApiError::Decode(format!("comment: {e}")))
    }

    /// `POST /spa/item/:uuid/like`. A **toggle** on the server: callers check
    /// `viewer_liked` first and send only when it differs (SYNC-DESIGN A3).
    pub async fn toggle_like(&self, uuid: &str, key: &str) -> Result<LikeResult, ApiError> {
        self.toggle_reaction(uuid, "like", key).await
    }

    /// `POST /spa/item/:uuid/star {"starred": on}` (`Item.php` star): sets the
    /// state rather than toggling, so a retry is harmless. Channel-local.
    pub async fn set_star(&self, uuid: &str, on: bool, key: &str) -> Result<(), ApiError> {
        let path = format!("/spa/item/{}/star", item_id(uuid)?);
        self.request_with_key(
            Method::POST,
            &path,
            Some(&json!({"starred": on})),
            Some(key),
        )
        .await?;
        Ok(())
    }

    /// `POST /spa/item/:uuid/{like,dislike,repeat}` (`Item.php` toggleReaction):
    /// a toggle like `toggle_like`; the response carries all fresh counts. A
    /// repeat of a private post is refused ("Cannot repeat a private post").
    pub async fn toggle_reaction(
        &self,
        uuid: &str,
        verb: &str,
        key: &str,
    ) -> Result<LikeResult, ApiError> {
        let path = format!("/spa/item/{}/{verb}", item_id(uuid)?);
        let v = self
            .request_with_key(Method::POST, &path, Some(&json!({})), Some(key))
            .await?;
        serde_json::from_value(v).map_err(|e| ApiError::Decode(format!("{verb}: {e}")))
    }
}

/// Response of `POST /spa/item/:uuid/comment`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Created {
    pub uuid: String,
    pub mid: String,
}

/// Response of `POST /spa/item/:uuid/{like,dislike,repeat}`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LikeResult {
    /// `"added"` or `"removed"`.
    pub state: String,
    pub like_count: u32,
    #[serde(default)]
    pub dislike_count: u32,
    #[serde(default)]
    pub announce_count: u32,
}

impl LikeResult {
    pub fn liked(&self) -> bool {
        self.state == "added"
    }
}

/// Percent-encodes a query value (everything but `A-Za-z0-9-_.~`).
fn query_escape(v: &str) -> String {
    v.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A channel nick as one path segment.
/// A wiki's or page's url name as the wiki addon makes it
/// (`NativeWiki::name_encode`): every character but `A-Za-z0-9-_.~` becomes
/// `(` + the hex of its UTF-8 bytes + `)`, so it's safe in a path.
pub fn wiki_name_encode(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
                c.to_string()
            } else {
                let mut b = [0; 4];
                let hex: String = c
                    .encode_utf8(&mut b)
                    .bytes()
                    .map(|x| format!("{x:02x}"))
                    .collect();
                format!("({hex})")
            }
        })
        .collect()
}

/// The reverse of `wiki_name_encode` (`NativeWiki::name_decode`).
/// PHP `urldecode` (`+` is a space).
fn form_decode(s: &str) -> String {
    reqwest::Url::parse(&format!("http://x/?v={s}"))
        .ok()
        .and_then(|u| u.query_pairs().next().map(|(_, v)| v.into_owned()))
        .unwrap_or_else(|| s.to_owned())
}

pub fn wiki_name_decode(url: &str) -> String {
    let mut out = Vec::new();
    let mut rest = url;
    while let Some(i) = rest.find('(') {
        out.extend_from_slice(&rest.as_bytes()[..i]);
        let tail = &rest[i + 1..];
        let hex = tail.split(')').next().unwrap_or("");
        let bytes: Option<Vec<u8>> = (hex.len().is_multiple_of(2) && tail.contains(')'))
            .then(|| {
                (0..hex.len())
                    .step_by(2)
                    .map(|j| u8::from_str_radix(&hex[j..j + 2], 16).ok())
                    .collect()
            })
            .flatten();
        match bytes {
            Some(b) if !b.is_empty() => {
                out.extend(b);
                rest = &tail[hex.len() + 1..];
            }
            _ => {
                out.push(b'(');
                rest = tail;
            }
        }
    }
    out.extend_from_slice(rest.as_bytes());
    String::from_utf8_lossy(&out).into_owned()
}

/// `"12"` → (false, 12), `"folder/3"` → (true, 3): a bookmark or a folder.
fn bookmark_target(t: &str) -> Result<(bool, u64), ApiError> {
    let (folder, id) = match t.strip_prefix("folder/") {
        Some(id) => (true, id),
        None => (false, t),
    };
    id.parse()
        .ok()
        .filter(|_| id.bytes().all(|b| b.is_ascii_digit()))
        .map(|id| (folder, id))
        .ok_or_else(|| ApiError::Invalid(format!("not a bookmark: {t:?}")))
}

/// A photo resource id or album (folder) hash: hex, maybe with dashes.
pub fn photo_id(id: &str) -> Result<&str, ApiError> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(ApiError::Invalid(format!("not a photo id: {id:?}")));
    }
    Ok(id)
}

/// A url name in a path: only what `wiki_name_encode` produces.
fn wiki_seg(name: &str) -> Result<&str, ApiError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.~()".contains(c))
    {
        return Err(ApiError::Invalid(format!("not a wiki url name: {name:?}")));
    }
    Ok(name)
}

fn nick_seg(nick: &str) -> Result<&str, ApiError> {
    if nick.is_empty()
        || !nick
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(ApiError::Invalid(format!("not a channel nick: {nick:?}")));
    }
    Ok(nick)
}

/// Items are addressed by uuid, which `resolveItem` (`Handlers/Item.php:1942`)
/// accepts and which needs no escaping, unlike full-URL mids.
fn item_id(uuid: &str) -> Result<&str, ApiError> {
    if uuid.is_empty() || !uuid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(ApiError::Invalid(format!("not an item uuid: {uuid:?}")));
    }
    Ok(uuid)
}

fn item_from(raw: Value) -> Result<Item, ApiError> {
    let mut item: Item =
        serde_json::from_value(raw.clone()).map_err(|e| ApiError::Decode(format!("item: {e}")))?;
    item.raw = raw;
    Ok(item)
}

fn field<T: DeserializeOwned>(mut v: Value, pointer: &str) -> Result<T, ApiError> {
    let x = v
        .pointer_mut(pointer)
        .map(Value::take)
        .ok_or_else(|| ApiError::Decode(format!("missing {pointer}")))?;
    serde_json::from_value(x).map_err(|e| ApiError::Decode(format!("{pointer}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let p = format!("{}/../../fixtures/api/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    }

    #[test]
    fn bookmark_targets_are_ids_only() {
        assert_eq!(bookmark_target("12").unwrap(), (false, 12));
        assert_eq!(bookmark_target("folder/3").unwrap(), (true, 3));
        for bad in ["", "+1", "folder/", "1/x", "../1", "folder/1?x"] {
            assert!(bookmark_target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn acl_hashes_lose_phps_urlencoding() {
        // zot6 hashes are base64url (unchanged); an ActivityPub hash is a URL.
        assert_eq!(form_decode("aB-_9"), "aB-_9");
        assert_eq!(
            form_decode("https%3A%2F%2Fm.example%2Fu%2Fa+b"),
            "https://m.example/u/a b"
        );
    }

    #[test]
    fn decodes_drafts() {
        let d: Vec<ServerDraft> = field(fixture("drafts.json"), "/data").unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].scope.as_str(), d[0].title.as_str()),
            ("post:new", "Half a thought")
        );
        assert!(d[0].extra.is_null() && d[0].updated > 0);
        assert!(d[0].server_mid.contains("/item/"));
        assert_eq!(d[1].scope, "dm:new");
        assert_eq!(d[1].extra["to"][0]["nick"], "utsuktafriend");
    }

    #[test]
    fn decodes_captured_fixtures() {
        let items: Vec<Item> = field(fixture("network-page.json"), "/data").unwrap();
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|i| !i.uuid.is_empty() && i.author.name == "Utsukta Spike")
        );
        let meta: PageMeta = field(fixture("network-empty-page.json"), "/meta").unwrap();
        assert!(!meta.has_more);
        let v: Viewer = field(fixture("nav.json"), "/data/viewer").unwrap();
        assert_eq!((v.uid, v.nick.as_str()), (53, "utsuktaspike"));
        let anon: Viewer = field(fixture("nav-anonymous.json"), "/data/viewer").unwrap();
        assert_eq!(anon.uid, 0);
        let one = item_from(field(fixture("item-get.json"), "/item").unwrap()).unwrap();
        assert!(one.viewer_liked && one.like_count == 1);
        let created = item_from(field(fixture("item-create.json"), "/data/post").unwrap()).unwrap();
        assert_eq!(created.title, "Fixture one");
        let c: Created = serde_json::from_value(fixture("item-comment.json")).unwrap();
        assert!(c.mid.ends_with(&c.uuid));
        let cs: Vec<Item> = field(fixture("item-comments.json"), "/comments").unwrap();
        assert!(!cs.is_empty() && cs.iter().all(|c| c.parent_mid != c.mid));
        let ns: Vec<Notification> = field(fixture("notifications.json"), "/data").unwrap();
        assert_eq!(ns.iter().filter(|n| !n.seen).count(), 2);
        assert_eq!(ns[0].message, "commented on your post");
        assert!(!ns[0].b64mid.is_empty());
        let cs: Vec<Connection> = field(fixture("connections.json"), "/data").unwrap();
        assert_eq!(cs[0].address, "utsuktafriend@hz-ddev.ddev.site");
        assert!(!cs[0].pending && !cs[0].is_forum);
        let pending: Vec<Connection> = field(fixture("connections-pending.json"), "/data").unwrap();
        assert!(pending[0].pending && pending[0].status == ["pending"]);
        let id: i64 = field(fixture("connections-connect.json"), "/data/abook_id").unwrap();
        assert_eq!(id, cs[0].id);
        let rooms: Vec<ChatRoom> = field(fixture("chat-rooms.json"), "/data/rooms").unwrap();
        assert_eq!(
            (rooms[0].name.as_str(), rooms[0].expire),
            ("Utsukta test room", 120)
        );
        let page: ChatPage = field(fixture("chat-messages.json"), "/data").unwrap();
        assert_eq!(page.messages.len(), 2);
        assert_eq!(
            page.messages[0].author_hash, page.viewer_hash,
            "first one is ours"
        );
        assert_eq!(page.presence.len(), 2);
        let since: ChatPage = field(fixture("chat-messages-since.json"), "/data").unwrap();
        assert_eq!(since.messages.len(), 1, "strictly after the given time");
        let l: LikeResult = serde_json::from_value(fixture("item-like.json")).unwrap();
        assert!(l.liked() && l.like_count == 1);
    }

    #[test]
    fn wiki_names_round_trip() {
        assert_eq!(wiki_name_encode("My page é"), "My(20)page(20)(c3a9)");
        assert_eq!(wiki_name_decode("My(20)page(20)(c3a9)"), "My page é");
        assert_eq!(wiki_name_decode("a(b"), "a(b");
        assert!(wiki_seg(&wiki_name_encode("a/b c")).is_ok());
        assert!(wiki_seg("a/b").is_err());
    }

    #[test]
    fn item_ids_must_be_uuids() {
        assert!(item_id("2cc085a4-42fe-4c6d-b3df-5a83c8a69306").is_ok());
        assert!(item_id("").is_err());
        assert!(item_id("https://hub/item/x").is_err());
        assert!(item_id("local:abc").is_err());
    }
}
