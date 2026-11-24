//! Minimal WebDAV client over the account's `/spa` session (API-ASSUMPTIONS
//! §10a: Hubzilla's DAV accepts the session cookie). Every path is relative to
//! the channel's DAV root, `/dav/<nick>`, and is percent-encoded here.

use std::path::Path;
use std::sync::Arc;

use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Method, Response, StatusCode};
use solidified_api::{ApiError, AuthProvider, Client};
use tokio::io::AsyncWriteExt;

use crate::DavError;
use crate::paths::{decode_percent, encode_path};
use crate::xml::{Entry, parse_multistatus};

/// Properties requested by every PROPFIND (SYNC-DESIGN B2).
const PROPS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getetag/><d:getlastmodified/><d:getcontentlength/><d:getcontenttype/></d:prop></d:propfind>"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    Zero,
    One,
    Infinity,
}

enum ReqBody<'a> {
    None,
    Xml(&'static str),
    File(&'a Path),
}

pub struct Dav<A> {
    client: Arc<Client<A>>,
    /// `https://hub/dav/<nick>`
    base_url: String,
    /// `/dav/<nick>`, decoded, for matching hrefs.
    base_path: String,
}

impl<A: AuthProvider> Dav<A> {
    pub fn new(client: Arc<Client<A>>, nick: &str) -> Self {
        let base_path = format!("/dav/{nick}");
        let base_url = format!(
            "{}/dav/{}",
            client.hub(),
            crate::paths::encode_segment(nick)
        );
        Self {
            client,
            base_url,
            base_path,
        }
    }

    fn url(&self, rel: &str, dir: bool) -> String {
        let enc = encode_path(rel);
        let mut u = if enc.is_empty() {
            self.base_url.clone()
        } else {
            format!("{}/{enc}", self.base_url)
        };
        if dir {
            u.push('/');
        }
        u
    }

    /// Sends one request with the session; after a 401, logs in again and
    /// retries once (the body is rebuilt, so file uploads can be retried).
    async fn send(
        &self,
        method: Method,
        url: &str,
        extra: &HeaderMap,
        body: ReqBody<'_>,
    ) -> Result<Response, DavError> {
        for attempt in 0..2 {
            let mut headers = self.client.session_headers().await?;
            headers.extend(extra.clone());
            let mut rb = self
                .client
                .http()
                .request(method.clone(), url)
                .headers(headers);
            rb = match &body {
                ReqBody::None => rb,
                ReqBody::Xml(x) => rb
                    .header(CONTENT_TYPE, "application/xml; charset=utf-8")
                    .body(*x),
                ReqBody::File(p) => {
                    let f = tokio::fs::File::open(p).await?;
                    let len = f.metadata().await?.len();
                    // Streams from disk; the file is never held in memory.
                    rb.header(CONTENT_LENGTH, len).body(reqwest::Body::from(f))
                }
            };
            let resp = rb.send().await.map_err(api_err)?;
            self.client.observe(resp.headers());
            if resp.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                self.client.reauth().await?;
                continue;
            }
            return Ok(resp);
        }
        unreachable!("the loop returns on its second attempt")
    }

    /// PROPFIND. `Depth::Infinity` is always done as a breadth-first walk of
    /// Depth-1 requests: Hubzilla's SabreDAV silently treats `infinity` as `1`
    /// unless the admin set `system.propfind_depth_infinity`
    /// (`core/vendor/sabre/dav/lib/DAV/Server.php:978`, `Zotlabs/Module/Dav.php:113`),
    /// and a client can't tell which it got.
    pub async fn list(&self, rel: &str, depth: Depth) -> Result<Vec<Entry>, DavError> {
        match depth {
            Depth::Infinity => self.walk(rel).await,
            d => self.propfind(rel, d).await,
        }
    }

    async fn walk(&self, rel: &str) -> Result<Vec<Entry>, DavError> {
        let mut out = Vec::new();
        let mut queue = vec![rel.to_owned()];
        while let Some(dir) = queue.pop() {
            for e in self.propfind(&dir, Depth::One).await? {
                if e.is_dir && e.path != dir.trim_matches('/') {
                    queue.push(e.path.clone());
                }
                if out.iter().all(|o: &Entry| o.path != e.path) {
                    out.push(e);
                }
            }
        }
        Ok(out)
    }

    async fn propfind(&self, rel: &str, depth: Depth) -> Result<Vec<Entry>, DavError> {
        let mut h = HeaderMap::new();
        h.insert(
            "depth",
            HeaderValue::from_static(match depth {
                Depth::Zero => "0",
                Depth::One => "1",
                Depth::Infinity => "infinity",
            }),
        );
        let method = Method::from_bytes(b"PROPFIND").expect("valid method");
        let resp = self
            .send(method, &self.url(rel, true), &h, ReqBody::Xml(PROPS))
            .await?;
        let status = resp.status();
        if status != StatusCode::MULTI_STATUS {
            return Err(status_err(status, resp).await);
        }
        let text = resp.text().await.map_err(api_err)?;
        parse_multistatus(&text, &self.base_path)
    }

    /// One resource's properties, or `None` if it doesn't exist.
    pub async fn stat(&self, rel: &str) -> Result<Option<Entry>, DavError> {
        match self.propfind(rel, Depth::Zero).await {
            Ok(es) => Ok(es.into_iter().find(|e| e.path == rel.trim_matches('/'))),
            Err(DavError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Downloads into `out`, starting at byte `from` (resume). Returns the bytes
    /// written; if the server ignored the range, `out` is truncated and the
    /// whole file written, so the result is always the complete file.
    pub async fn get_to(
        &self,
        rel: &str,
        from: u64,
        out: &mut tokio::fs::File,
    ) -> Result<u64, DavError> {
        let mut h = HeaderMap::new();
        if from > 0 {
            h.insert(
                "range",
                HeaderValue::from_str(&format!("bytes={from}-")).expect("ascii"),
            );
        }
        let mut resp = self
            .send(Method::GET, &self.url(rel, false), &h, ReqBody::None)
            .await?;
        let status = resp.status();
        match status {
            StatusCode::PARTIAL_CONTENT if from > 0 => {}
            StatusCode::OK => {
                out.set_len(0).await?;
                use tokio::io::AsyncSeekExt;
                out.seek(std::io::SeekFrom::Start(0)).await?;
            }
            // Range starts at/after the end: nothing more to fetch.
            StatusCode::RANGE_NOT_SATISFIABLE => return Ok(0),
            _ => return Err(status_err(status, resp).await),
        }
        let mut n = 0u64;
        while let Some(chunk) = resp.chunk().await.map_err(api_err)? {
            out.write_all(&chunk).await?;
            n += chunk.len() as u64;
        }
        out.flush().await?;
        Ok(n)
    }

    /// Uploads a local file. `create_only` sends `If-None-Match: *`, so it fails
    /// with `Precondition` instead of overwriting (SYNC-DESIGN B6).
    pub async fn put_file(
        &self,
        rel: &str,
        local: &Path,
        create_only: bool,
    ) -> Result<(), DavError> {
        let mut h = HeaderMap::new();
        if create_only {
            h.insert("if-none-match", HeaderValue::from_static("*"));
        }
        let resp = self
            .send(Method::PUT, &self.url(rel, false), &h, ReqBody::File(local))
            .await?;
        match resp.status() {
            s if s.is_success() => Ok(()),
            s => Err(status_err(s, resp).await),
        }
    }

    /// Creates a collection; an existing one (405) is fine.
    pub async fn mkcol(&self, rel: &str) -> Result<(), DavError> {
        let method = Method::from_bytes(b"MKCOL").expect("valid method");
        let resp = self
            .send(
                method,
                &self.url(rel, true),
                &HeaderMap::new(),
                ReqBody::None,
            )
            .await?;
        match resp.status() {
            s if s.is_success() || s == StatusCode::METHOD_NOT_ALLOWED => Ok(()),
            s => Err(status_err(s, resp).await),
        }
    }

    /// Deletes a file or (recursively) a collection; already gone is fine.
    pub async fn delete(&self, rel: &str, dir: bool) -> Result<(), DavError> {
        let resp = self
            .send(
                Method::DELETE,
                &self.url(rel, dir),
                &HeaderMap::new(),
                ReqBody::None,
            )
            .await?;
        match resp.status() {
            s if s.is_success() || s == StatusCode::NOT_FOUND => Ok(()),
            s => Err(status_err(s, resp).await),
        }
    }

    /// Renames within one folder, without overwriting (`Overwrite: F` → 412).
    ///
    /// Moving to another folder is refused: Hubzilla's `Directory::moveInto`
    /// (`core/Zotlabs/Storage/Directory.php:500-511`) ignores the target name,
    /// keeps the old one and resolves clashes as `name(1).ext` instead of 412,
    /// so the result can't be predicted (verified live, API-ASSUMPTIONS §10a).
    pub async fn rename(&self, from: &str, to: &str, dir: bool) -> Result<(), DavError> {
        let parent = |p: &str| {
            p.trim_matches('/')
                .rsplit_once('/')
                .map_or("", |x| x.0)
                .to_owned()
        };
        if parent(from) != parent(to) {
            return Err(DavError::Status {
                status: 400,
                message: "moving between folders is not supported by Hubzilla's DAV".into(),
            });
        }
        let mut h = HeaderMap::new();
        let dest = self.url(to, dir);
        h.insert(
            "destination",
            HeaderValue::from_str(&dest).map_err(|e| DavError::Xml(e.to_string()))?,
        );
        h.insert("overwrite", HeaderValue::from_static("F"));
        let method = Method::from_bytes(b"MOVE").expect("valid method");
        let resp = self
            .send(method, &self.url(from, dir), &h, ReqBody::None)
            .await?;
        match resp.status() {
            s if s.is_success() => Ok(()),
            s => Err(status_err(s, resp).await),
        }
    }

    /// The decoded URL path of the DAV root, e.g. `/dav/alice`.
    pub fn base_path(&self) -> &str {
        &self.base_path
    }
}

fn api_err(e: reqwest::Error) -> DavError {
    DavError::Api(if e.is_connect() {
        ApiError::Connect(e)
    } else {
        ApiError::Network(e)
    })
}

async fn status_err(status: StatusCode, resp: Response) -> DavError {
    // Sabre sends `<s:message>`; keep it short and free of URLs.
    let body = resp.text().await.unwrap_or_default();
    let message = body
        .split("<s:message>")
        .nth(1)
        .and_then(|m| m.split("</s:message>").next())
        .map(decode_percent)
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("").to_owned());
    match status.as_u16() {
        404 => DavError::NotFound,
        412 => DavError::Precondition,
        401 => DavError::Api(ApiError::Auth(message)),
        s => DavError::Status { status: s, message },
    }
}
