use std::time::Duration;

use reqwest::Method;
use reqwest::header::RETRY_AFTER;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::auth::{AuthProvider, Hub};
use crate::error::{ApiError, classify};
use crate::models::{ChatPage, ChatRoom, Connection, Item, Notification, Page, PageMeta, Viewer};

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

    /// `GET <path>` → its `data` as-is, for read-only documents the caller
    /// shows without a typed model (widget data). `path` starts with `/spa/`.
    pub async fn get_data(&self, path: &str) -> Result<Value, ApiError> {
        let v = self.request(Method::GET, path, None).await?;
        field(v, "/data")
    }

    /// `POST /spa/widget-layout {"layout": …}` (`Handlers/WidgetLayout.php`):
    /// replaces the whole shared layout; `Null` clears it. Idempotent.
    pub async fn save_widget_layout(&self, layout: &Value) -> Result<(), ApiError> {
        let body = json!({ "layout": layout });
        self.request(Method::POST, "/spa/widget-layout", Some(&body))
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

    /// `POST /spa/chat/:nick/:room/messages {since?, limit}`: the newest
    /// messages, or those strictly after `since` (1-second resolution: callers
    /// pass a second earlier and dedupe by id). A read, no CSRF needed.
    pub async fn chat_messages(
        &self,
        nick: &str,
        room: i64,
        since: Option<&str>,
    ) -> Result<ChatPage, ApiError> {
        let mut body = json!({ "limit": 100 });
        if let Some(s) = since {
            body["since"] = json!(s);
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
    /// alike). It keeps the item's ACL, categories (`category` left out),
    /// slug, series/deck and language. Idempotent.
    pub async fn item_edit(
        &self,
        uuid: &str,
        body: &str,
        title: &str,
        summary: &str,
    ) -> Result<(), ApiError> {
        let b =
            json!({"body": body, "title": title, "summary": summary, "mimetype": "text/bbcode"});
        let path = format!("/spa/item/{}/edit", item_id(uuid)?);
        self.request(Method::POST, &path, Some(&b)).await.map(drop)
    }

    /// `POST /spa/{articles|cards}/:nick` without `post_id`: a new article or
    /// card (`Handlers/Articles.php`, `Cards.php` post). `page` is the request
    /// body as the web's composers build it. Not idempotent.
    pub async fn collection_create(
        &self,
        plural: &str,
        nick: &str,
        page: &Value,
    ) -> Result<(), ApiError> {
        if !matches!(plural, "articles" | "cards") {
            return Err(ApiError::Invalid(format!("not a collection: {plural:?}")));
        }
        let path = format!("/spa/{plural}/{}", nick_seg(nick)?);
        self.request(Method::POST, &path, Some(page))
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
    pub async fn create_post(&self, title: &str, body: &str, key: &str) -> Result<Item, ApiError> {
        let req = json!({"title": title, "body": body, "mimetype": "text/bbcode"});
        let v = self
            .request_with_key(Method::POST, "/spa/item", Some(&req), Some(key))
            .await?;
        item_from(field(v, "/data/post")?)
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
        let path = format!("/spa/item/{}/like", item_id(uuid)?);
        let v = self
            .request_with_key(Method::POST, &path, Some(&json!({})), Some(key))
            .await?;
        serde_json::from_value(v).map_err(|e| ApiError::Decode(format!("like: {e}")))
    }
}

/// Response of `POST /spa/item/:uuid/comment`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Created {
    pub uuid: String,
    pub mid: String,
}

/// Response of `POST /spa/item/:uuid/like`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LikeResult {
    /// `"added"` or `"removed"`.
    pub state: String,
    pub like_count: u32,
}

impl LikeResult {
    pub fn liked(&self) -> bool {
        self.state == "added"
    }
}

/// A channel nick as one path segment.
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
    fn item_ids_must_be_uuids() {
        assert!(item_id("2cc085a4-42fe-4c6d-b3df-5a83c8a69306").is_ok());
        assert!(item_id("").is_err());
        assert!(item_id("https://hub/item/x").is_err());
        assert!(item_id("local:abc").is_err());
    }
}
