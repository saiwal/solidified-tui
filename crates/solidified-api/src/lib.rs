//! Typed client for the Hubzilla-Solidified /spa API. No TUI or OS dependencies.

mod auth;
mod client;
mod error;
mod models;

pub use auth::{AuthProvider, Cookies, Credentials, Hub, SessionAuth};
pub use client::{Client, Order, http_client};
pub use error::ApiError;
pub use models::{Item, Page, PageMeta, Person, Viewer};
