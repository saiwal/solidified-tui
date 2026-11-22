use std::time::Duration;

use reqwest::Method;
use reqwest::header::RETRY_AFTER;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::auth::{AuthProvider, Hub};
use crate::error::{ApiError, classify};
use crate::models::{Item, Page, PageMeta, Viewer};

/// The HTTP client every process should share: rustls, bounded timeouts.
pub fn http_client() -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .user_agent(concat!("utsukta/", env!("CARGO_PKG_VERSION")))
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

    /// `GET /spa/nav` → the logged-in viewer (`uid == 0` when not logged in).
    pub async fn viewer(&self) -> Result<Viewer, ApiError> {
        let v = self.request(Method::GET, "/spa/nav", None).await?;
        field(v, "/data/viewer")
    }

    /// `GET /spa/network`: one page of thread roots (comments are fetched per thread).
    pub async fn network(&self, start: u32, order: Order) -> Result<Page<Item>, ApiError> {
        let path = format!("/spa/network?order={}&start={start}", order.as_str());
        let v = self.request(Method::GET, &path, None).await?;
        let meta: PageMeta = field(v.clone(), "/meta")?;
        let raw: Vec<Value> = field(v, "/data")?;
        let items = raw
            .into_iter()
            .map(|r| {
                let mut item: Item = serde_json::from_value(r.clone())
                    .map_err(|e| ApiError::Decode(format!("item: {e}")))?;
                item.raw = r;
                Ok(item)
            })
            .collect::<Result<_, ApiError>>()?;
        Ok(Page { items, meta })
    }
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
    }
}
