//! Response models. Only fields the client uses are typed; callers that need
//! more keep the raw JSON (`Item::raw`) so new server fields need no code change.

use serde::Deserialize;
use serde_json::Value;

/// `meta` of a `Response::paginate` page (`Response.php:20-30`).
#[derive(Debug, Clone, Deserialize)]
pub struct PageMeta {
    pub offset: u32,
    pub limit: u32,
    pub root_count: u32,
    pub has_more: bool,
}

#[derive(Debug, Clone)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub meta: PageMeta,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Person {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub url: String,
}

/// A post or comment as formatted by `Concerns/FormatsItems.php::formatItem`.
#[derive(Debug, Clone, Deserialize)]
pub struct Item {
    pub uuid: String,
    pub mid: String,
    pub parent_mid: String,
    pub thr_parent: String,
    pub created: String,
    pub edited: String,
    /// Absent on articles and cards (`ItemCollection.php`).
    #[serde(default)]
    pub commented: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// `""` means BBCode, like `text/bbcode`.
    #[serde(default)]
    pub mimetype: String,
    #[serde(default)]
    pub comment_count: u32,
    #[serde(default)]
    pub like_count: u32,
    #[serde(default)]
    pub viewer_liked: bool,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub author: Person,
    /// The full object as received.
    #[serde(skip)]
    pub raw: Value,
}

/// `viewer` from `GET /spa/nav`. Anonymous viewers have `uid == 0`.
#[derive(Debug, Clone, Deserialize)]
pub struct Viewer {
    pub uid: u64,
    #[serde(default)]
    pub nick: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub addr: String,
}

/// A row of `GET /spa/notifications` (`Handlers/Notifications.php:58-79`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Notification {
    /// Stable id of the hub's `notify` row: the dedupe key for desktop alerts.
    pub notify_id: i64,
    #[serde(default)]
    pub notify_link: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub photo: String,
    /// In the **hub's** timezone, not UTC (API-ASSUMPTIONS §9).
    #[serde(default)]
    pub when: String,
    /// Plain text, e.g. "commented on your post"; the actor is in `name`.
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub seen: bool,
    /// Item uuid for item notifications, else empty.
    #[serde(default)]
    pub b64mid: String,
}

/// A row of `GET /spa/connections` (`Handlers/Connections.php` formatRow).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Connection {
    /// `abook_id`: the id the connection endpoints take.
    pub id: i64,
    #[serde(default)]
    pub xchan_hash: String,
    #[serde(default)]
    pub name: String,
    /// `nick@host`.
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub photo: String,
    #[serde(default)]
    pub network: String,
    #[serde(default)]
    pub is_forum: bool,
    /// Hub-local time the connection was made.
    #[serde(default)]
    pub connected: String,
    #[serde(default)]
    pub role: String,
    /// They asked to connect and are waiting for our approval.
    #[serde(default)]
    pub pending: bool,
    /// Flags such as `pending`, `blocked`, `ignored`, `hidden`, `archived`.
    #[serde(default)]
    pub status: Vec<String>,
    #[serde(default)]
    pub unreachable: bool,
}

/// A chat room of a channel (`GET /spa/chat/:nick`, `Handlers/Chat.php`).
/// A draft kept on the hub (`Handlers/Drafts.php` formatDraft): an
/// unpublished item. `scope` says what it is for (`post:new`,
/// `article:edit:<uuid>`, `wiki:<wiki>:<page>`, `dm:new`, …); `updated` is
/// its last edit in ms. `extra` is the web composer's own bag (DM recipients,
/// ACL, …), passed through untouched.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerDraft {
    pub server_mid: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub updated: i64,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub extra: Value,
    /// The composer's own fields beside `extra` (articles, cards, webpages,
    /// posts).
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub category: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChatRoom {
    pub id: i64,
    #[serde(default)]
    pub name: String,
    /// Minutes until the hub deletes a message (0: never).
    #[serde(default)]
    pub expire: i64,
    /// How many people are present.
    #[serde(default)]
    pub in_room: i64,
    #[serde(default)]
    pub is_owner: bool,
}

/// One chat message. `body` is BBCode.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChatMessage {
    pub id: i64,
    #[serde(default)]
    pub body: String,
    /// Hub-local time, 1-second resolution.
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub author_url: String,
    #[serde(default)]
    pub author_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChatPresence {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub status: String,
}

/// `POST /spa/live/token` → `data` (`Handlers/Live.php`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LiveToken {
    /// The sidecar's websocket URL (`wss://<hub>/live` by default).
    pub url: String,
    /// Protocol version; frames carry the same `v`.
    pub v: u32,
    pub token: String,
    /// The topics the token grants: those asked for that we may join.
    #[serde(default)]
    pub topics: Vec<String>,
    /// Which live features the admin enabled (`chat`, `dm`, `notify`, `collab`).
    #[serde(default)]
    pub features: Vec<String>,
}

/// `POST /spa/chat/:nick/:room/messages`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChatPage {
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub presence: Vec<ChatPresence>,
    /// Our own xchan hash: identifies our messages (lost-response lookups).
    #[serde(default)]
    pub viewer_hash: String,
    #[serde(default)]
    pub room_name: String,
}
