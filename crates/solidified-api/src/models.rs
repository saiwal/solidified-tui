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
