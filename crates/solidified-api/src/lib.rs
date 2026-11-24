//! Typed client for the Hubzilla-Solidified /spa API. No TUI or OS dependencies.

mod auth;
mod client;
mod error;
mod models;

pub use auth::{AuthProvider, Cookies, Credentials, Hub, SessionAuth};
pub use client::{Client, Created, LikeResult, Order, http_client};
pub use error::ApiError;
pub use models::{
    ChatMessage, ChatPage, ChatPresence, ChatRoom, Connection, Item, Notification, Page, PageMeta,
    Person, Viewer,
};

/// The HTTP client type `http_client()` returns, so callers needn't depend on reqwest.
pub type HttpClient = reqwest::Client;
