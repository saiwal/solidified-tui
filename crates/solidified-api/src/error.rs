use reqwest::StatusCode;
use serde_json::Value;

/// Every failure a caller can get from this crate, classified so the outbox can
/// decide between retry, re-auth and permanent failure (SYNC-DESIGN A2).
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The request provably never reached the server (DNS, refused, TLS). Always safe to retry.
    #[error("cannot connect: {0}")]
    Connect(#[source] reqwest::Error),
    /// Timeout or broken connection after the request may have been sent.
    #[error("network error: {0}")]
    Network(#[source] reqwest::Error),
    /// 401: missing or expired session, or wrong credentials.
    #[error("authentication failed: {0}")]
    Auth(String),
    /// 403 "Invalid CSRF token".
    #[error("CSRF token rejected")]
    Csrf,
    /// 429.
    #[error("rate limited")]
    RateLimited { retry_after: Option<u64> },
    /// 5xx.
    #[error("server error {status}: {message}")]
    Server { status: u16, message: String },
    /// Other 4xx, or an `{"error": "..."}` body sent with HTTP 200.
    #[error("rejected ({status}): {message}")]
    Rejected { status: u16, message: String },
    /// Response body did not have the expected shape.
    #[error("unexpected response: {0}")]
    Decode(String),
    /// Bad input from the caller (e.g. an unparsable hub address).
    #[error("{0}")]
    Invalid(String),
}

impl ApiError {
    pub(crate) fn from_reqwest(e: reqwest::Error) -> Self {
        if e.is_connect() {
            Self::Connect(e)
        } else if e.is_decode() {
            Self::Decode(e.to_string())
        } else {
            Self::Network(e)
        }
    }
}

const CSRF_MESSAGE: &str = "Invalid CSRF token";

/// Turn a response into its JSON body or an error. Handles all four shapes the
/// server emits (API-ASSUMPTIONS §2): `{data, meta?}`, a bare object,
/// `{"error": {status, message}}`, and `{"error": "<string>"}` with HTTP 200.
pub(crate) fn classify(
    status: StatusCode,
    retry_after: Option<u64>,
    body: &[u8],
) -> Result<Value, ApiError> {
    let json: Option<Value> = serde_json::from_slice(body).ok();
    let message = match json.as_ref().and_then(|v| v.get("error")) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(e) => Some(
            e.get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_owned(),
        ),
        None => None,
    };

    if status.is_success() {
        return match (json, message) {
            (Some(_), Some(m)) => Err(ApiError::Rejected {
                status: status.as_u16(),
                message: m,
            }),
            (Some(v), None) => Ok(v),
            (None, _) => Err(ApiError::Decode(format!(
                "HTTP {status} with a non-JSON body"
            ))),
        };
    }

    let message = message.unwrap_or_else(|| {
        status
            .canonical_reason()
            .unwrap_or("unknown error")
            .to_owned()
    });
    Err(match status.as_u16() {
        401 => ApiError::Auth(message),
        403 if message == CSRF_MESSAGE => ApiError::Csrf,
        429 => ApiError::RateLimited { retry_after },
        s @ 500..=599 => ApiError::Server { status: s, message },
        s => ApiError::Rejected { status: s, message },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../../fixtures/api/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn envelope_shapes() {
        let ok = StatusCode::OK;
        assert!(classify(ok, None, &fixture("network-page.json")).is_ok());
        assert!(classify(ok, None, &fixture("item-like.json")).is_ok());
        assert!(matches!(
            classify(ok, None, &fixture("error-200-item.json")),
            Err(ApiError::Rejected { status: 200, ref message }) if message.contains("not found")
        ));
        assert!(matches!(
            classify(
                StatusCode::UNAUTHORIZED,
                None,
                &fixture("error-401-network.json")
            ),
            Err(ApiError::Auth(m)) if m == "Authentication required"
        ));
        assert!(matches!(
            classify(StatusCode::FORBIDDEN, None, &fixture("error-403-csrf.json")),
            Err(ApiError::Csrf)
        ));
        assert!(matches!(
            classify(
                StatusCode::FORBIDDEN,
                None,
                br#"{"error":{"status":403,"message":"Permission denied"}}"#
            ),
            Err(ApiError::Rejected { status: 403, .. })
        ));
        assert!(matches!(
            classify(StatusCode::TOO_MANY_REQUESTS, Some(30), b"{}"),
            Err(ApiError::RateLimited {
                retry_after: Some(30)
            })
        ));
        assert!(matches!(
            classify(StatusCode::BAD_GATEWAY, None, b"<html>"),
            Err(ApiError::Server { status: 502, .. })
        ));
        assert!(matches!(
            classify(ok, None, b"<html>"),
            Err(ApiError::Decode(_))
        ));
    }
}
