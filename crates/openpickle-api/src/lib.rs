//! Client for the Pickle character API (`https://character-api-prod.picklemem.com`).
//!
//! The wire contract is documented in `ts/README.md`; the TypeScript client in `ts/` is the
//! reference this crate follows.

pub mod attachment;
mod client;
pub mod content;
pub mod events;
pub mod kakao;
pub mod passkey;
pub mod stytch;
pub mod types;

pub use client::{
    AccessTokenClaims, Auth, ClientOptions, ClientProfile, Credentials, DEFAULT_BASE_URL,
    ENDPOINT_RESOLVER_URL, EndPhoneCallOptions, ExternalSessionLocker, LoginSession, PickleClient,
    RequestOptions, RotateCallback, SendMessageOptions, SessionLockGuard, SessionSnapshot,
    TokenProvider, decode_access_token, random_nonce, resolve_backend_endpoints,
};
pub use events::{PickleEvent, SseFrame, SseParser};
pub use reqwest::Method;
pub use types::*;

/// A non-2xx response.
#[derive(Clone, Debug)]
pub struct ApiError {
    pub method: Method,
    pub path: String,
    pub status: u16,
    /// The server's reason code (`{"detail": "..."}`), when it sent one.
    pub detail: Option<String>,
    /// The response body as received.
    pub body: bytes::Bytes,
}

impl ApiError {
    /// `401 {"detail": "session_not_found"}`: the rotating refresh chain is broken or revoked.
    pub fn is_session_not_found(&self) -> bool {
        self.status == 401 && self.detail.as_deref() == Some("session_not_found")
    }

    /// `403 {"detail": "account_suspended"}`: do not retry; surface to the user.
    pub fn is_account_suspended(&self) -> bool {
        self.status == 403 && self.detail.as_deref() == Some("account_suspended")
    }

    /// `409 {"detail": "phone_taken", ...}`: SMS login attempted on a phone bound to an OAuth
    /// provider (Kakao, Apple, etc.). Some live responses return `"method": "unknown"`.
    pub fn is_phone_taken(&self) -> bool {
        self.status == 409 && self.detail.as_deref() == Some("phone_taken")
    }

    /// `409 {"detail": "phone_taken", "method": "kakao"}`: SMS login attempted on a Kakao-bound phone.
    pub fn is_phone_taken_kakao(&self) -> bool {
        if !self.is_phone_taken() {
            return false;
        }
        serde_json::from_slice::<serde_json::Value>(&self.body)
            .ok()
            .and_then(|v| {
                v.get("method")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            == Some("kakao")
    }

    /// HTML 403 from the CDN (CloudFront) rather than a JSON API error — usually a stale build header.
    pub fn is_cdn_forbidden(&self) -> bool {
        if self.status != 403 || self.detail.is_some() {
            return false;
        }
        let text = String::from_utf8_lossy(&self.body);
        let lower = text.to_ascii_lowercase();
        lower.contains("<html") || lower.contains("cloudfront") || lower.contains("<!doctype")
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} failed with {}",
            self.method, self.path, self.status
        )?;
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Api(Box<ApiError>),
    #[error("this client is signed out; give it credentials first")]
    SignedOut,
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("{method} {path}: unexpected response body: {source}")]
    Decode {
        method: Method,
        path: String,
        source: serde_json::Error,
    },
    #[error("could not encode the request body: {0}")]
    Encode(serde_json::Error),
    #[error(
        "custom HTTP clients require PickleClient::new_with_http_builder for attachment uploads"
    )]
    UploadTransport,
    #[error("not a JWT")]
    InvalidToken,
    #[error("value is not allowed in an HTTP header")]
    InvalidHeader,
    /// The rotation callback failed. The new refresh token was not stored, so the client does
    /// not use the access token it came with; the next request offers it to the callback again.
    #[error("storing the rotated login session token failed: {0}")]
    Rotate(std::io::Error),
    /// The task that refreshes the login session stopped before it finished.
    #[error("the login session refresh did not finish")]
    RefreshAborted,
    /// A Passkey challenge or credential was refused before it reached the server.
    #[error(transparent)]
    Passkey(#[from] passkey::PasskeyError),
}

impl Error {
    /// The API error, if the server answered with a non-2xx status.
    pub fn api(&self) -> Option<&ApiError> {
        match self {
            Self::Api(error) => Some(error),
            _ => None,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
