//! Minimal WebDAV client and three-way file sync (SYNC-DESIGN Part B).

mod client;
pub mod decide;
pub mod paths;
mod sync;
mod xml;

pub use client::{Dav, Depth};
pub use sync::{Options, Report, Root, conflict_path, date, sync_root};
pub use xml::{Entry, parse_http_date, parse_multistatus};

use solidified_api::ApiError;

#[derive(Debug, thiserror::Error)]
pub enum DavError {
    /// Network, auth, and other errors shared with the API client.
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error("not found")]
    NotFound,
    /// 412: `If-None-Match: *` hit an existing file, or `Overwrite: F` an existing target.
    #[error("precondition failed (the target exists)")]
    Precondition,
    #[error("server said {status}: {message}")]
    Status { status: u16, message: String },
    #[error("bad response: {0}")]
    Xml(String),
    #[error("local file: {0}")]
    Io(#[from] std::io::Error),
    /// A sync pass stopped on purpose (safety guard) or a file needs another try.
    #[error("{0}")]
    Stopped(String),
}
