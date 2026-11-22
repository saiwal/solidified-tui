use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::{Mutex, MutexGuard};

use reqwest::header::{COOKIE, HeaderMap, HeaderValue, SET_COOKIE};
use serde_json::{Value, json};

use crate::error::{ApiError, classify};

/// A hub's base URL, normalized to `scheme://host[:port]` (ARCHITECTURE §3).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hub(String);

impl Hub {
    /// Accepts `hub.example`, `https://hub.example/`, `http://127.0.0.1:8080/x`, ...
    /// A missing scheme means https.
    pub fn parse(s: &str) -> Result<Self, ApiError> {
        let s = s.trim();
        let full = if s.contains("://") {
            s.to_owned()
        } else {
            format!("https://{s}")
        };
        let url = reqwest::Url::parse(&full)
            .map_err(|e| ApiError::Invalid(format!("invalid hub address {s:?}: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(ApiError::Invalid(format!("invalid hub address {s:?}")));
        }
        Ok(Self(url.origin().ascii_serialization()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.0)
    }
}

impl fmt::Display for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Username (email or channel nick) and account password.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Supplies per-request auth headers and recovers from auth failures.
/// One provider serves one `(hub, channel)` account.
pub trait AuthProvider: Send + Sync {
    /// Headers for one request. `write` = the request mutates (needs CSRF).
    fn headers(&self, write: bool) -> impl Future<Output = Result<HeaderMap, ApiError>> + Send;
    /// Called after a 401; re-establishes the session or fails with `ApiError::Auth`.
    fn refresh(&self) -> impl Future<Output = Result<(), ApiError>> + Send;
    /// Called after a 403 "Invalid CSRF token"; the next write fetches a new token.
    fn csrf_rejected(&self) {}
    /// Sees every response's headers (for `Set-Cookie`).
    fn observe(&self, _headers: &HeaderMap) {}
}

/// Minimal single-host cookie jar: name → value, no paths, domains or expiry.
/// Enough for Hubzilla, whose session is one `PHPSESSID` cookie that only
/// changes at login (verified against ddev, see API-ASSUMPTIONS §3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cookies(BTreeMap<String, String>);

impl Cookies {
    /// Parses the `a=b; c=d` form produced by `Display`.
    pub fn parse(s: &str) -> Self {
        Self(
            s.split(';')
                .filter_map(|p| p.trim().split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn update(&mut self, headers: &HeaderMap) {
        for h in headers.get_all(SET_COOKIE) {
            let Ok(h) = h.to_str() else { continue };
            let mut parts = h.split(';');
            let Some((name, value)) = parts.next().and_then(|p| p.trim().split_once('=')) else {
                continue;
            };
            let deleted =
                value == "deleted" || parts.any(|a| a.trim().eq_ignore_ascii_case("max-age=0"));
            if deleted {
                self.0.remove(name);
            } else {
                self.0.insert(name.to_owned(), value.to_owned());
            }
        }
    }

    fn header(&self) -> Option<HeaderValue> {
        if self.0.is_empty() {
            return None;
        }
        HeaderValue::from_str(&self.to_string()).ok()
    }
}

impl fmt::Display for Cookies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (k, v)) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{k}={v}")?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct SessionState {
    cookies: Cookies,
    csrf: Option<String>,
}

/// Session-cookie auth, the only kind `/spa/*` accepts today (API-ASSUMPTIONS §3).
/// With credentials it logs in again when the session expires.
pub struct SessionAuth {
    http: reqwest::Client,
    hub: Hub,
    creds: Option<Credentials>,
    state: Mutex<SessionState>,
}

impl SessionAuth {
    /// From a stored session (`Cookies` display form). `creds` enable re-login on 401.
    pub fn new(
        http: reqwest::Client,
        hub: Hub,
        session: Cookies,
        creds: Option<Credentials>,
    ) -> Self {
        Self {
            http,
            hub,
            creds,
            state: Mutex::new(SessionState {
                cookies: session,
                csrf: None,
            }),
        }
    }

    /// Logs in and returns the provider plus the channel nick the hub selected.
    pub async fn login(
        http: reqwest::Client,
        hub: Hub,
        creds: Credentials,
    ) -> Result<(Self, String), ApiError> {
        let auth = Self::new(http, hub, Cookies::default(), Some(creds));
        let nick = auth.do_login().await?;
        Ok((auth, nick))
    }

    /// The current session, for persisting. Changes after a re-login.
    pub fn session(&self) -> Cookies {
        self.lock().cookies.clone()
    }

    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cookie_headers(&self) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(v) = self.lock().cookies.header() {
            h.insert(COOKIE, v);
        }
        h
    }

    /// GET or POST without going through the retry logic of `Client`.
    async fn raw(&self, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
        let url = self.hub.url(path);
        let rb = match body {
            Some(b) => self.http.post(url).json(&b),
            None => self.http.get(url),
        };
        let resp = rb
            .headers(self.cookie_headers())
            .send()
            .await
            .map_err(ApiError::from_reqwest)?;
        self.observe(resp.headers());
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(ApiError::from_reqwest)?;
        classify(status, None, &bytes)
    }

    /// `GET /spa/login` for a form token, then `POST /spa/login` (`Handlers/Login.php`).
    async fn do_login(&self) -> Result<String, ApiError> {
        let creds = self.creds.as_ref().ok_or_else(|| {
            ApiError::Auth("session expired and no stored password; log in again".into())
        })?;
        {
            let mut s = self.lock();
            s.cookies = Cookies::default();
            s.csrf = None;
        }
        let token = self.raw("/spa/login", None).await?;
        let token = str_at(&token, "/data/token")?;
        let resp = self
            .raw(
                "/spa/login",
                Some(json!({
                    "username": creds.username,
                    "password": creds.password,
                    "token": token,
                    "remember": true,
                })),
            )
            .await?;
        str_at(&resp, "/data/nick")
    }
}

impl AuthProvider for SessionAuth {
    async fn headers(&self, write: bool) -> Result<HeaderMap, ApiError> {
        if write && self.lock().csrf.is_none() {
            let v = self.raw("/spa/csrf", None).await?;
            self.lock().csrf = Some(str_at(&v, "/data/token")?);
        }
        let mut h = self.cookie_headers();
        if write && let Some(t) = &self.lock().csrf {
            let v = HeaderValue::from_str(t).map_err(|e| ApiError::Decode(e.to_string()))?;
            h.insert("x-csrf-token", v);
        }
        Ok(h)
    }

    async fn refresh(&self) -> Result<(), ApiError> {
        self.do_login().await.map(drop)
    }

    fn csrf_rejected(&self) {
        self.lock().csrf = None;
    }

    fn observe(&self, headers: &HeaderMap) {
        self.lock().cookies.update(headers);
    }
}

fn str_at(v: &Value, pointer: &str) -> Result<String, ApiError> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ApiError::Decode(format!("missing {pointer}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_normalization() {
        let p = |s| Hub::parse(s).map(|h| h.0);
        assert_eq!(p("hub.example").unwrap(), "https://hub.example");
        assert_eq!(
            p(" https://Hub.Example/some/path/ ").unwrap(),
            "https://hub.example"
        );
        assert_eq!(
            p("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(p("https://hub.example:443").unwrap(), "https://hub.example");
        assert!(p("ftp://hub.example").is_err());
        assert!(p("").is_err());
    }

    #[test]
    fn cookie_jar() {
        let mut c = Cookies::default();
        let mut h = HeaderMap::new();
        h.append(SET_COOKIE, "PHPSESSID=abc; path=/; secure".parse().unwrap());
        h.append(SET_COOKIE, "spa_login_tok=t; Max-Age=600".parse().unwrap());
        c.update(&h);
        assert_eq!(c.to_string(), "PHPSESSID=abc; spa_login_tok=t");

        let mut h = HeaderMap::new();
        h.append(
            SET_COOKIE,
            "spa_login_tok=deleted; Max-Age=0".parse().unwrap(),
        );
        h.append(SET_COOKIE, "PHPSESSID=new; path=/".parse().unwrap());
        c.update(&h);
        assert_eq!(c.to_string(), "PHPSESSID=new");
        assert_eq!(Cookies::parse(&c.to_string()), c);
    }

    #[test]
    fn credentials_debug_hides_password() {
        let c = Credentials {
            username: "u".into(),
            password: "hunter2".into(),
        };
        assert!(!format!("{c:?}").contains("hunter2"));
    }
}
