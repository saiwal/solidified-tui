//! Typed client for the Hubzilla-Solidified /spa API. No TUI or OS dependencies.

mod auth;
mod client;
mod error;
pub mod jellyfin;
mod models;

pub use auth::{AuthProvider, Cookies, Credentials, Hub, SessionAuth};
pub use client::{
    Client, Created, LikeResult, Order, http_client, photo_id, wiki_name_decode, wiki_name_encode,
};
pub use error::ApiError;
pub use models::{
    ChatMessage, ChatPage, ChatPresence, ChatRoom, Connection, Item, LiveToken, Notification, Page,
    PageMeta, Person, ServerDraft, Viewer,
};

/// The HTTP client type `http_client()` returns, so callers needn't depend on reqwest.
pub type HttpClient = reqwest::Client;
