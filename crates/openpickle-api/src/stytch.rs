//! Public Stytch Consumer OAuth configuration for Pickle Sign in with Apple and Google.
//!
//! Like [`crate::kakao`], these are public client identifiers shipped in the Pickle app, not
//! client secrets. The flow uses RFC 7636 PKCE S256:
//!
//! 1. Direct the user's browser to `GET https://api.stytch.com/v1/public/oauth/{apple|google}/start`
//!    with `public_token`, `login_redirect_url`, `signup_redirect_url`, `code_challenge`, and
//!    `code_challenge_method=S256`.
//! 2. Receive `com.pickle.client.auth://google?token=<oauth_token>&stytch_token_type=oauth`.
//! 3. Exchange `{token, code_verifier}` at `POST https://web.stytch.com/sdk/v1/oauth/authenticate`
//!    for a Stytch `session_jwt`.
//! 4. Exchange `{"kind": "stytch_session", "session_jwt": ...}` at Pickle's
//!    `POST /api/login-sessions`.

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::Duration;

pub const STYTCH_PUBLIC_TOKEN: &str = "public-token-live-6a52f1b2-e5b8-4470-9858-eb145d610c3a";
pub const STYTCH_REDIRECT_URI: &str = "com.pickle.client.auth://google";
pub const STYTCH_OAUTH_START_BASE: &str = "https://api.stytch.com/v1/public/oauth";
pub const STYTCH_AUTHENTICATE_URL: &str = "https://web.stytch.com/sdk/v1/oauth/authenticate";
pub const STYTCH_PASSKEY_DOMAIN: &str = "pickle.com";
pub const STYTCH_WEBAUTHN_START_URL: &str =
    "https://web.stytch.com/sdk/v1/webauthn/authenticate/start/primary";
pub const STYTCH_WEBAUTHN_AUTHENTICATE_URL: &str =
    "https://web.stytch.com/sdk/v1/webauthn/authenticate";
/// The iOS app's native Apple path: it posts an `ASAuthorizationAppleIDProvider` identity token
/// and raw nonce here. There is no browser equivalent — Pickle never registered the Stytch Return
/// URL on its Apple Services ID, so `appleid.apple.com` refuses the web flow with `invalid_request`.
pub const STYTCH_APPLE_ID_TOKEN_AUTHENTICATE_URL: &str =
    "https://api.stytch.com/sdk/v1/oauth/apple/id_token/authenticate";
pub const STYTCH_APP_IDENTIFIER: &str = "com.pickle.client";
pub const STYTCH_APP_VERSION: &str = "1.1.23";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StytchOAuthProvider {
    Apple,
    Google,
}

impl StytchOAuthProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Google => "google",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Apple => "Apple",
            Self::Google => "Google",
        }
    }
}

#[derive(Clone)]
pub struct StytchConfig {
    pub public_token: String,
    pub redirect_uri: String,
    pub passkey_domain: String,
    pub app_identifier: String,
    pub app_version: String,
    pub start_base: String,
    pub authenticate_url: String,
    pub webauthn_start_url: String,
    pub webauthn_authenticate_url: String,
    pub apple_id_token_authenticate_url: String,
    pub session_duration_minutes: u32,
}

impl Default for StytchConfig {
    fn default() -> Self {
        Self {
            public_token: STYTCH_PUBLIC_TOKEN.into(),
            redirect_uri: STYTCH_REDIRECT_URI.into(),
            passkey_domain: STYTCH_PASSKEY_DOMAIN.into(),
            app_identifier: STYTCH_APP_IDENTIFIER.into(),
            app_version: STYTCH_APP_VERSION.into(),
            start_base: STYTCH_OAUTH_START_BASE.into(),
            authenticate_url: STYTCH_AUTHENTICATE_URL.into(),
            webauthn_start_url: STYTCH_WEBAUTHN_START_URL.into(),
            webauthn_authenticate_url: STYTCH_WEBAUTHN_AUTHENTICATE_URL.into(),
            apple_id_token_authenticate_url: STYTCH_APPLE_ID_TOKEN_AUTHENTICATE_URL.into(),
            session_duration_minutes: 60,
        }
    }
}

/// Challenge returned by `POST /sdk/v1/webauthn/authenticate/start/primary`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyChallenge {
    pub domain: String,
    pub origin: String,
    pub request_options_json: String,
}

// Deliberately no Debug: PKCE verifier must not reach logs.
pub struct StytchAuthorization {
    pub provider: StytchOAuthProvider,
    pub url: String,
    pub verifier: String,
}

#[derive(Debug, thiserror::Error)]
pub enum StytchError {
    #[error("expected a Pickle Stytch redirect URL (com.pickle.client.auth://...) or OAuth token")]
    InvalidRedirect,
    #[error("sign-in authorization was denied")]
    Denied,
    #[error("could not generate PKCE randomness")]
    Random,
    #[error("invalid Stytch OAuth start URL")]
    InvalidUrl,
    #[error("Stytch token exchange failed")]
    Network,
    #[error("Stytch token exchange timed out")]
    Timeout,
    #[error("Stytch authenticate endpoint returned status {status}{detail}")]
    Status { status: u16, detail: String },
    #[error("Stytch response has no session_jwt")]
    MissingSessionJwt,
    #[error("Stytch WebAuthn start response has no public_key_credential_request_options")]
    MissingPasskeyOptions,
    #[error("expected a WebAuthn public_key_credential JSON object with id and response")]
    InvalidPasskeyCredential,
    #[error("expected an Apple identityToken JWT (three base64url segments with a JSON payload)")]
    InvalidIdentityToken,
}

/// What a pasted Apple `identityToken` claims, read locally before anything is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppleIdentityToken {
    /// The `aud` entries; Stytch expects the Pickle app id ([`STYTCH_APP_IDENTIFIER`]).
    pub audiences: Vec<String>,
    /// `exp` minus now; non-positive means the token is already dead.
    pub seconds_until_expiry: i64,
    /// Whether the JWT carries a `nonce` claim (requiring the matching raw `nonce` on submit).
    pub has_nonce: bool,
}

/// Decodes an Apple `identityToken` without verifying the signature (Stytch does that), so a
/// stale or wrong-audience token is refused here instead of burning a request.
pub fn inspect_apple_identity_token(token: &str) -> Result<AppleIdentityToken, StytchError> {
    let token = token.trim();
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(StytchError::InvalidIdentityToken);
    };
    if header.is_empty() || signature.is_empty() || parts.next().is_some() {
        return Err(StytchError::InvalidIdentityToken);
    }
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| StytchError::InvalidIdentityToken)?;
    let value: serde_json::Value =
        serde_json::from_slice(&payload).map_err(|_| StytchError::InvalidIdentityToken)?;
    let mut audiences: Vec<String> = match value.get("aud") {
        Some(serde_json::Value::String(one)) => vec![one.clone()],
        Some(serde_json::Value::Array(many)) => many
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    audiences.sort();
    audiences.dedup();
    let exp = value
        .get("exp")
        .and_then(serde_json::Value::as_i64)
        .ok_or(StytchError::InvalidIdentityToken)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| StytchError::InvalidIdentityToken)?
        .as_secs() as i64;
    let has_nonce = value
        .get("nonce")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| !s.is_empty());
    Ok(AppleIdentityToken {
        audiences,
        seconds_until_expiry: exp - now,
        has_nonce,
    })
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

impl StytchConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(val) = std::env::var("PICKLE_STYTCH_PUBLIC_TOKEN")
            && !val.trim().is_empty()
        {
            cfg.public_token = val.trim().to_owned();
        }
        if let Ok(val) = std::env::var("PICKLE_STYTCH_REDIRECT_URI")
            && !val.trim().is_empty()
        {
            cfg.redirect_uri = val.trim().to_owned();
        }
        if let Ok(val) = std::env::var("PICKLE_STYTCH_PASSKEY_DOMAIN")
            && !val.trim().is_empty()
        {
            cfg.passkey_domain = val.trim().to_owned();
        }
        cfg
    }

    pub fn scheme(&self) -> &str {
        self.redirect_uri
            .split_once(':')
            .map(|(scheme, _)| scheme)
            .unwrap_or("com.pickle.client.auth")
    }

    pub fn authorize(
        &self,
        provider: StytchOAuthProvider,
    ) -> Result<StytchAuthorization, StytchError> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| StytchError::Random)?;
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let base = self.start_base.trim_end_matches('/');
        let mut url = Url::parse(&format!("{base}/{}/start", provider.as_str()))
            .map_err(|_| StytchError::InvalidUrl)?;
        url.query_pairs_mut().extend_pairs([
            ("public_token", self.public_token.as_str()),
            ("login_redirect_url", self.redirect_uri.as_str()),
            ("signup_redirect_url", self.redirect_uri.as_str()),
            ("code_challenge", &challenge(&verifier)),
            ("code_challenge_method", "S256"),
        ]);
        Ok(StytchAuthorization {
            provider,
            url: url.into(),
            verifier,
        })
    }

    pub fn parse_token(&self, input: &str) -> Result<String, StytchError> {
        let input = input.trim();
        if input.is_empty() || input.chars().any(char::is_whitespace) {
            return Err(StytchError::InvalidRedirect);
        }
        if !input.contains(':') {
            return if input.contains(['?', '&', '#', '/']) {
                Err(StytchError::InvalidRedirect)
            } else {
                Ok(input.into())
            };
        }
        let mut url = Url::parse(input).map_err(|_| StytchError::InvalidRedirect)?;
        let pairs: Vec<_> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if url.fragment().is_some() {
            return Err(StytchError::InvalidRedirect);
        }
        url.set_query(None);
        if url.as_str() != self.redirect_uri
            && url.as_str().strip_suffix('/') != Some(self.redirect_uri.as_str())
        {
            return Err(StytchError::InvalidRedirect);
        }
        if pairs
            .iter()
            .any(|(k, _)| k == "error" || k == "error_type" || k == "stytch_error")
        {
            return Err(StytchError::Denied);
        }
        let tokens: Vec<_> = pairs.iter().filter(|(k, _)| k == "token").collect();
        match tokens.as_slice() {
            [(_, token)] if !token.is_empty() && !token.chars().any(char::is_whitespace) => {
                Ok(token.clone())
            }
            _ => Err(StytchError::InvalidRedirect),
        }
    }

    fn sdk_client_header(&self) -> String {
        let payload = json!({
            "app": {
                "identifier": self.app_identifier,
                "version": self.app_version,
            },
            "sdk": {
                "identifier": "stytch-android",
                "version": "0.60.0",
            },
            "os": {
                "identifier": "Android",
                "version": "15",
            },
            "device": {
                "identifier": "Pixel",
                "screenSize": "(1080,2400)",
            },
        });
        STANDARD.encode(payload.to_string().as_bytes())
    }

    fn authenticate_request(&self, http: &Client, token: &str, verifier: &str) -> RequestBuilder {
        let basic = STANDARD.encode(format!("{}:{}", self.public_token, self.public_token));
        let body = json!({
            "token": token,
            "code_verifier": verifier,
            "session_duration_minutes": self.session_duration_minutes,
        });
        http.post(&self.authenticate_url)
            .header("Authorization", format!("Basic {basic}"))
            .header("X-SDK-Client", self.sdk_client_header())
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(30))
            .body(body.to_string())
    }

    pub async fn exchange_token(&self, token: &str, verifier: &str) -> Result<String, StytchError> {
        self.send_authenticate(|http| self.authenticate_request(http, token, verifier))
            .await
    }

    /// `POST /sdk/v1/oauth/apple/id_token/authenticate`: trades a native Apple `identityToken`
    /// (one the entitled iOS app minted for `com.pickle.client`) and optional raw `nonce` for a
    /// Stytch `session_jwt`.
    ///
    /// Only the app can mint this token — Apple rejects the web flow because Pickle never
    /// registered the Return URL — so the caller supplies one, captured from the app's own
    /// Apple sign-in. Check expiry and audience first with [`inspect_apple_identity_token`].
    pub async fn authenticate_apple_id_token(
        &self,
        identity_token: &str,
        nonce: Option<&str>,
    ) -> Result<String, StytchError> {
        self.send_authenticate(|http| {
            let basic = STANDARD.encode(format!("{}:{}", self.public_token, self.public_token));
            let mut body = serde_json::Map::new();
            body.insert("id_token".into(), json!(identity_token));
            if let Some(nonce) = nonce.map(str::trim).filter(|s| !s.is_empty()) {
                body.insert("nonce".into(), json!(nonce));
            }
            body.insert(
                "session_duration_minutes".into(),
                json!(self.session_duration_minutes),
            );
            http.post(&self.apple_id_token_authenticate_url)
                .header("Authorization", format!("Basic {basic}"))
                .header("X-SDK-Client", self.sdk_client_header())
                .header("Content-Type", "application/json")
                .timeout(Duration::from_secs(30))
                .body(serde_json::Value::Object(body).to_string())
        })
        .await
    }

    async fn send_authenticate(
        &self,
        build: impl FnOnce(&Client) -> RequestBuilder,
    ) -> Result<String, StytchError> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| StytchError::Network)?;
        let response = build(&http).send().await.map_err(transport_error)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(transport_error)?;
        if !status.is_success() {
            let detail = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|v| {
                    let et = v.get("error_type").and_then(serde_json::Value::as_str);
                    let msg = v.get("error_message").and_then(serde_json::Value::as_str);
                    match (et, msg) {
                        (Some(et), Some(msg)) => Some(format!(" ({et}: {msg})")),
                        (Some(et), None) => Some(format!(" ({et})")),
                        (None, Some(msg)) => Some(format!(" ({msg})")),
                        (None, None) => None,
                    }
                })
                .unwrap_or_default();
            return Err(StytchError::Status {
                status: status.as_u16(),
                detail,
            });
        }
        #[derive(Deserialize)]
        struct WrappedData {
            #[serde(default)]
            session_jwt: Option<String>,
        }
        #[derive(Deserialize)]
        struct AuthResponse {
            #[serde(default)]
            session_jwt: Option<String>,
            #[serde(default)]
            data: Option<WrappedData>,
        }
        let parsed: AuthResponse =
            serde_json::from_slice(&bytes).map_err(|_| StytchError::MissingSessionJwt)?;
        let jwt = parsed
            .session_jwt
            .or_else(|| parsed.data.and_then(|d| d.session_jwt))
            .unwrap_or_default();
        if jwt.is_empty() {
            return Err(StytchError::MissingSessionJwt);
        }
        Ok(jwt)
    }

    fn passkey_start_request(&self, http: &Client) -> RequestBuilder {
        let basic = STANDARD.encode(format!("{}:{}", self.public_token, self.public_token));
        let body = json!({
            "domain": self.passkey_domain,
            "return_passkey_credential_options": true,
        });
        http.post(&self.webauthn_start_url)
            .header("Authorization", format!("Basic {basic}"))
            .header("X-SDK-Client", self.sdk_client_header())
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(30))
            .body(body.to_string())
    }

    fn passkey_authenticate_request(
        &self,
        http: &Client,
        public_key_credential_json: &str,
    ) -> RequestBuilder {
        let basic = STANDARD.encode(format!("{}:{}", self.public_token, self.public_token));
        let body = json!({
            "public_key_credential": public_key_credential_json,
            "session_duration_minutes": self.session_duration_minutes,
        });
        http.post(&self.webauthn_authenticate_url)
            .header("Authorization", format!("Basic {basic}"))
            .header("X-SDK-Client", self.sdk_client_header())
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(30))
            .body(body.to_string())
    }

    /// Starts an unauthenticated primary Passkey (discoverable WebAuthn) login for `pickle.com`.
    pub async fn start_passkey_auth(&self) -> Result<PasskeyChallenge, StytchError> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| StytchError::Network)?;
        let response = self
            .passkey_start_request(&http)
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(transport_error)?;
        if !status.is_success() {
            return Err(stytch_status_error(status.as_u16(), &bytes));
        }
        #[derive(Deserialize)]
        struct WrappedStart {
            #[serde(default)]
            public_key_credential_request_options: Option<String>,
        }
        #[derive(Deserialize)]
        struct StartResponse {
            #[serde(default)]
            public_key_credential_request_options: Option<String>,
            #[serde(default)]
            data: Option<WrappedStart>,
        }
        let parsed: StartResponse =
            serde_json::from_slice(&bytes).map_err(|_| StytchError::MissingPasskeyOptions)?;
        let options_json = parsed
            .public_key_credential_request_options
            .or_else(|| {
                parsed
                    .data
                    .and_then(|d| d.public_key_credential_request_options)
            })
            .unwrap_or_default();
        let options_val: serde_json::Value =
            serde_json::from_str(&options_json).map_err(|_| StytchError::MissingPasskeyOptions)?;
        if options_val
            .get("challenge")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(StytchError::MissingPasskeyOptions);
        }
        let validated = crate::passkey::PasskeyChallenge::from_options_json(
            &options_json,
            &self.passkey_domain,
        )
        .map_err(|_| StytchError::MissingPasskeyOptions)?;
        Ok(PasskeyChallenge {
            domain: validated.domain,
            origin: validated.origin,
            request_options_json: validated.request_options_json,
        })
    }

    /// Completes a Passkey assertion with Stytch and returns the Stytch `session_jwt`.
    pub async fn authenticate_passkey(
        &self,
        public_key_credential_json: &str,
    ) -> Result<String, StytchError> {
        let trimmed = public_key_credential_json.trim();
        let parsed_cred: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|_| StytchError::InvalidPasskeyCredential)?;
        let has_id = parsed_cred
            .get("id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|v| !v.is_empty());
        let has_response = parsed_cred
            .get("response")
            .is_some_and(serde_json::Value::is_object);
        if !has_id || !has_response {
            return Err(StytchError::InvalidPasskeyCredential);
        }
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| StytchError::Network)?;
        let response = self
            .passkey_authenticate_request(&http, trimmed)
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(transport_error)?;
        if !status.is_success() {
            return Err(stytch_status_error(status.as_u16(), &bytes));
        }
        #[derive(Deserialize)]
        struct WrappedData {
            #[serde(default)]
            session_jwt: Option<String>,
        }
        #[derive(Deserialize)]
        struct AuthResponse {
            #[serde(default)]
            session_jwt: Option<String>,
            #[serde(default)]
            data: Option<WrappedData>,
        }
        let parsed: AuthResponse =
            serde_json::from_slice(&bytes).map_err(|_| StytchError::MissingSessionJwt)?;
        let jwt = parsed
            .session_jwt
            .or_else(|| parsed.data.and_then(|d| d.session_jwt))
            .unwrap_or_default();
        if jwt.is_empty() {
            return Err(StytchError::MissingSessionJwt);
        }
        Ok(jwt)
    }
}

fn stytch_status_error(status: u16, bytes: &[u8]) -> StytchError {
    let detail = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| {
            let et = v.get("error_type").and_then(serde_json::Value::as_str);
            let msg = v.get("error_message").and_then(serde_json::Value::as_str);
            match (et, msg) {
                (Some(et), Some(msg)) => Some(format!(" ({et}: {msg})")),
                (Some(et), None) => Some(format!(" ({et})")),
                (None, Some(msg)) => Some(format!(" ({msg})")),
                (None, None) => None,
            }
        })
        .unwrap_or_default();
    StytchError::Status { status, detail }
}

fn transport_error(error: reqwest::Error) -> StytchError {
    if error.is_timeout() {
        StytchError::Timeout
    } else {
        StytchError::Network
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsigned_jwt(payload: &str) -> String {
        format!(
            "{}.{}.signature",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#),
            URL_SAFE_NO_PAD.encode(payload.as_bytes())
        )
    }

    #[test]
    fn inspects_an_apple_identity_token() {
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let token = unsigned_jwt(&format!(
            r#"{{"iss":"https://appleid.apple.com","aud":"com.pickle.client","exp":{future}}}"#
        ));
        let info = inspect_apple_identity_token(&token).unwrap();
        assert_eq!(info.audiences, vec!["com.pickle.client".to_string()]);
        assert!(info.seconds_until_expiry > 0);
        assert!(!info.has_nonce);

        let with_nonce = unsigned_jwt(&format!(
            r#"{{"iss":"https://appleid.apple.com","aud":"com.pickle.client","exp":{future},"nonce":"abc"}}"#
        ));
        assert!(inspect_apple_identity_token(&with_nonce).unwrap().has_nonce);
    }

    #[test]
    fn reads_an_audience_array() {
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let token = unsigned_jwt(&format!(
            r#"{{"aud":["com.pickle.client","other"],"exp":{future}}}"#
        ));
        let info = inspect_apple_identity_token(&token).unwrap();
        assert!(info.audiences.iter().any(|a| a == "com.pickle.client"));
    }

    #[test]
    fn flags_an_expired_token() {
        let token = unsigned_jwt(r#"{"aud":"com.pickle.client","exp":1000}"#);
        let info = inspect_apple_identity_token(&token).unwrap();
        assert!(info.seconds_until_expiry <= 0);
    }

    #[test]
    fn refuses_tokens_that_are_not_jwts() {
        for bad in [
            "",
            "  ",
            "not-a-jwt",
            "two.segments",
            "four.part.token.here",
            "h.e30.sig.extra",
            "h.!!!.sig",
            ".e30.sig",
            "h.e30.",
        ] {
            assert!(
                inspect_apple_identity_token(bad).is_err(),
                "should fail: {bad}"
            );
        }
    }

    #[test]
    fn pkce_and_wire_contract() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let config = StytchConfig::default();
        let pending = config.authorize(StytchOAuthProvider::Apple).unwrap();
        assert_eq!(pending.verifier.len(), 43);
        let url = Url::parse(&pending.url).unwrap();
        assert_eq!(url.path(), "/v1/public/oauth/apple/start");
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["public_token"], STYTCH_PUBLIC_TOKEN);
        assert_eq!(query["login_redirect_url"], STYTCH_REDIRECT_URI);
        assert_eq!(query["signup_redirect_url"], STYTCH_REDIRECT_URI);
        assert_eq!(query["code_challenge"], challenge(&pending.verifier));
        assert_eq!(query["code_challenge_method"], "S256");

        let req = config
            .authenticate_request(&Client::new(), "oauth-tok-123", &pending.verifier)
            .build()
            .unwrap();
        assert_eq!(req.method(), "POST");
        assert!(req.headers().contains_key("authorization"));
        assert!(req.headers().contains_key("x-sdk-client"));
        let body: serde_json::Value =
            serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body["token"], "oauth-tok-123");
        assert_eq!(body["code_verifier"], pending.verifier);
        assert_eq!(body["session_duration_minutes"], 60);
    }

    #[test]
    fn parses_stytch_redirect_and_raw_token() {
        let config = StytchConfig::default();
        assert_eq!(config.parse_token(" raw-tok ").unwrap(), "raw-tok");
        assert_eq!(
            config
                .parse_token(&format!(
                    "{STYTCH_REDIRECT_URI}?token=tok%2B1&stytch_token_type=oauth"
                ))
                .unwrap(),
            "tok+1"
        );
        assert_eq!(
            config
                .parse_token(&format!(
                    "{STYTCH_REDIRECT_URI}/?token=tok%2B1&stytch_token_type=oauth"
                ))
                .unwrap(),
            "tok+1"
        );
        for bad in [
            "",
            "https://example.com?token=x",
            "a b",
            "?token=x",
            &format!("{STYTCH_REDIRECT_URI}?token=a&token=b"),
        ] {
            assert!(config.parse_token(bad).is_err(), "should fail: {bad}");
        }
        assert!(matches!(
            config.parse_token(&format!("{STYTCH_REDIRECT_URI}?error=access_denied")),
            Err(StytchError::Denied)
        ));
    }

    #[test]
    fn passkey_wire_contract() {
        let config = StytchConfig::default();
        let start = config
            .passkey_start_request(&Client::new())
            .build()
            .unwrap();
        assert_eq!(start.method(), "POST");
        assert_eq!(start.url().as_str(), STYTCH_WEBAUTHN_START_URL);
        assert!(start.headers().contains_key("authorization"));
        assert!(start.headers().contains_key("x-sdk-client"));
        let start_body: serde_json::Value =
            serde_json::from_slice(start.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(start_body["domain"], "pickle.com");
        assert_eq!(start_body["return_passkey_credential_options"], true);

        let cred = r#"{"id":"abc","rawId":"abc","type":"public-key","response":{"clientDataJSON":"e30","authenticatorData":"AA","signature":"BB","userHandle":"CC"}}"#;
        let auth = config
            .passkey_authenticate_request(&Client::new(), cred)
            .build()
            .unwrap();
        assert_eq!(auth.method(), "POST");
        assert_eq!(auth.url().as_str(), STYTCH_WEBAUTHN_AUTHENTICATE_URL);
        let auth_body: serde_json::Value =
            serde_json::from_slice(auth.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(auth_body["public_key_credential"], cred);
        assert_eq!(auth_body["session_duration_minutes"], 60);
    }
}
