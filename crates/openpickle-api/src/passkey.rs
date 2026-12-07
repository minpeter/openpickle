//! Pickle's own Passkey (WebAuthn) sign-in.
//!
//! This is **not** Stytch. Pickle's iOS app adds passkeys through its own backend
//! (`api/account/passkeys`) and starts a sign-in with `api/login-sessions/passkey-options`,
//! so a passkey registered in the app has no Stytch counterpart — submitting it to Stytch's
//! `webauthn/authenticate` answers `404 webauthn_registration_not_found`.
//!
//! Both endpoints require the app identity headers ([`Auth::App`]); no custom header is added
//! here to get past a refusal. Pickle's edge also refuses automated clients by IP, so a fetch can
//! answer `403` from one network and work from another; a caller can always supply the options
//! JSON itself, and [`PasskeyChallenge`] is built locally with the same fail-closed checks.
//!
//! The sign-in ends in the ordinary `ls_…` session chain, so refresh, rotation and storage rules
//! are the ones [`crate::LoginSession`] already applies.

use serde::Deserialize;
use serde_json::Value;

/// The relying party every assertion must be bound to.
pub const PASSKEY_RP_ID: &str = "pickle.com";

/// `POST /api/login-sessions/passkey-options`
pub const PASSKEY_OPTIONS_PATH: &str = "/api/login-sessions/passkey-options";

/// What a Passkey sign-in needs before an authenticator is touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyChallenge {
    /// The relying party to sign for. Checked against [`PASSKEY_RP_ID`] before signing.
    pub domain: String,
    /// The origin the signature is bound to: always `https://<domain>`.
    pub origin: String,
    /// WebAuthn `publicKey` request options, as JSON, for the authenticator helper.
    pub request_options_json: String,
    /// Pickle's handle for this ceremony, when the response carries one; sent back on sign-in.
    pub challenge_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PasskeyError {
    #[error("expected WebAuthn request options JSON")]
    Empty,
    #[error("WebAuthn request options are not valid JSON: {0}")]
    InvalidOptions(serde_json::Error),
    #[error("WebAuthn request options carry no rpId")]
    MissingRpId,
    #[error("WebAuthn rpId `{0}` is not a bare domain")]
    MalformedRpId(String),
    #[error("this Passkey challenge is for `{found}`, not `{expected}`; refusing to sign")]
    WrongRelyingParty { expected: String, found: String },
    #[error("expected a WebAuthn public_key_credential JSON object with id and response")]
    InvalidCredential,
}

fn is_bare_domain(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | ':' | '?' | '#' | '@'))
}

/// Options as the server has been seen to send them: under `options` (the live
/// `passkey-options` response), under `public_key_credential_request_options`, or wrapped in
/// `data`.
#[derive(Deserialize)]
struct OptionsEnvelope {
    #[serde(default)]
    options: Option<Value>,
    #[serde(default)]
    public_key_credential_request_options: Option<Value>,
    #[serde(default)]
    challenge_id: Option<String>,
    #[serde(default)]
    rp_id: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    origin: Option<String>,
    #[serde(default)]
    data: Option<Box<OptionsEnvelope>>,
}

impl OptionsEnvelope {
    /// Flattens the `data` wrapper the SDK-style responses use.
    fn unwrap_data(mut self) -> Self {
        // One level is all the API has ever wrapped with; deeper nesting stays unread.
        if let Some(inner) = self.data.take() {
            let mut inner = inner.unwrap_data();
            inner.options = inner.options.take().or(self.options.take());
            inner.public_key_credential_request_options = inner
                .public_key_credential_request_options
                .take()
                .or(self.public_key_credential_request_options.take());
            inner.challenge_id = inner.challenge_id.take().or(self.challenge_id.take());
            inner.rp_id = inner.rp_id.take().or(self.rp_id.take());
            inner.domain = inner.domain.take().or(self.domain.take());
            inner.origin = inner.origin.take().or(self.origin.take());
            return inner;
        }
        self
    }
}

impl PasskeyChallenge {
    /// Builds a challenge from the options the server (or a person) supplied, and refuses it
    /// unless it is for [`PASSKEY_RP_ID`].
    ///
    /// A Passkey assertion is a signature for a relying party; signing a challenge for someone
    /// else's domain is exactly what a phishing prompt asks for, so this fails closed.
    pub fn from_options_json(options: &str, expected_rp_id: &str) -> Result<Self, PasskeyError> {
        let options = options.trim();
        if options.is_empty() {
            return Err(PasskeyError::Empty);
        }
        if !is_bare_domain(expected_rp_id) {
            return Err(PasskeyError::MalformedRpId(expected_rp_id.to_owned()));
        }
        let parsed: Value = serde_json::from_str(options).map_err(PasskeyError::InvalidOptions)?;
        let rp_id = parsed
            .get("rpId")
            .and_then(Value::as_str)
            .ok_or(PasskeyError::MissingRpId)?;
        if !is_bare_domain(rp_id) {
            return Err(PasskeyError::MalformedRpId(rp_id.to_owned()));
        }
        if rp_id != expected_rp_id {
            return Err(PasskeyError::WrongRelyingParty {
                expected: expected_rp_id.to_owned(),
                found: rp_id.to_owned(),
            });
        }
        // A server-sent `origin` is advisory: it must agree with the rpId, and it is never
        // trusted over it.
        if let Some(origin) = parsed.get("origin").and_then(Value::as_str)
            && origin != format!("https://{rp_id}")
        {
            return Err(PasskeyError::WrongRelyingParty {
                expected: format!("https://{rp_id}"),
                found: origin.to_owned(),
            });
        }
        Ok(Self {
            domain: rp_id.to_owned(),
            origin: format!("https://{rp_id}"),
            request_options_json: options.to_owned(),
            challenge_id: None,
        })
    }

    /// Reads a `passkey-options` response into a challenge, keeping Pickle's `challenge_id`
    /// for the sign-in when it carries one. A body with no recognizable wrapper is treated as
    /// the raw request options themselves, so what a person pastes and what the endpoint
    /// answers go through the same checks.
    pub fn from_options_response(body: &[u8], expected_rp_id: &str) -> Result<Self, PasskeyError> {
        let envelope: OptionsEnvelope =
            serde_json::from_slice(body).map_err(PasskeyError::InvalidOptions)?;
        let envelope = envelope.unwrap_data();
        let options = match envelope
            .options
            .or(envelope.public_key_credential_request_options)
        {
            Some(Value::String(text)) => text,
            Some(value @ Value::Object(_)) => value.to_string(),
            Some(_) => return Err(PasskeyError::MissingRpId),
            // No wrapper field: the body itself is the request options (still JSON — the
            // envelope parse above already established that, so it is valid UTF-8).
            None => String::from_utf8_lossy(body).trim().to_owned(),
        };
        let mut challenge = Self::from_options_json(&options, expected_rp_id)?;
        // The declared relying party must agree with the options' own `rpId`.
        for declared in [envelope.rp_id, envelope.domain] {
            if let Some(declared) = declared
                && declared != challenge.domain
            {
                return Err(PasskeyError::WrongRelyingParty {
                    expected: challenge.domain.clone(),
                    found: declared,
                });
            }
        }
        if let Some(origin) = envelope.origin
            && origin != challenge.origin
        {
            return Err(PasskeyError::WrongRelyingParty {
                expected: challenge.origin.clone(),
                found: origin,
            });
        }
        challenge.challenge_id = envelope.challenge_id.filter(|id| !id.is_empty());
        Ok(challenge)
    }
}

/// Checks the credential the authenticator produced and returns it as the JSON object the
/// request body carries; a credential that is not a JSON object with `id` and `response` is
/// refused before anything is sent. `authenticatorAttachment` is normalized to `platform` —
/// see the comment inside.
pub(crate) fn credential_body_value(credential: &str) -> Result<Value, PasskeyError> {
    let trimmed = credential.trim();
    if trimmed.is_empty() {
        return Err(PasskeyError::InvalidCredential);
    }
    let mut parsed: Value =
        serde_json::from_str(trimmed).map_err(|_| PasskeyError::InvalidCredential)?;
    let object = parsed.as_object().ok_or(PasskeyError::InvalidCredential)?;
    let has_id = object
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    let has_response = object
        .get("response")
        .is_some_and(|response| response.is_object() || response.is_string());
    if !has_id || !has_response {
        return Err(PasskeyError::InvalidCredential);
    }
    // Every passkey Pickle's backend knows was registered by the iOS app on the phone's platform
    // authenticator; caBLE is only the transport, but libraries stamp it "cross-platform". The
    // assertion signature does not cover this field, so report the authenticator, not the cable.
    if let Some(object) = parsed.as_object_mut() {
        object.insert(
            "authenticatorAttachment".to_owned(),
            Value::String("platform".to_owned()),
        );
    }
    Ok(parsed)
}

/// Rejects a credential that is not a WebAuthn `publicKeyCredential` before anything is sent.
///
/// [`crate::PickleClient::login_with_passkey`] applies the same check; a caller that wants to
/// report the failure itself can ask first.
pub fn validate_credential(credential: &str) -> Result<(), PasskeyError> {
    credential_body_value(credential).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTIONS: &str = r#"{"challenge":"Y2hhbGxlbmdl","rpId":"pickle.com","allowCredentials":[],"timeout":300000,"userVerification":"discouraged"}"#;

    #[test]
    fn binds_the_origin_to_the_challenge_rp_id() {
        let challenge = PasskeyChallenge::from_options_json(OPTIONS, PASSKEY_RP_ID).unwrap();
        assert_eq!(challenge.domain, "pickle.com");
        assert_eq!(challenge.origin, "https://pickle.com");
        assert_eq!(challenge.request_options_json, OPTIONS);
        assert_eq!(challenge.challenge_id, None);
    }

    #[test]
    fn refuses_a_challenge_for_another_relying_party() {
        let other = OPTIONS.replace("pickle.com", "evil.example");
        assert!(matches!(
            PasskeyChallenge::from_options_json(&other, PASSKEY_RP_ID),
            Err(PasskeyError::WrongRelyingParty { .. })
        ));
        for host in ["pickle.com.evil.example", "sub.pickle.com", "pickle.co"] {
            let options = OPTIONS.replace("pickle.com", host);
            assert!(
                PasskeyChallenge::from_options_json(&options, PASSKEY_RP_ID).is_err(),
                "should fail: {host}"
            );
        }
    }

    #[test]
    fn refuses_a_foreign_origin_inside_the_options() {
        let options = OPTIONS.replace(
            r#""allowCredentials":[]"#,
            r#""allowCredentials":[],"origin":"https://evil.example""#,
        );
        assert!(matches!(
            PasskeyChallenge::from_options_json(&options, PASSKEY_RP_ID),
            Err(PasskeyError::WrongRelyingParty { .. })
        ));
    }

    #[test]
    fn refuses_unusable_options() {
        for bad in [
            "",
            "   ",
            "not json",
            r#"{"challenge":"Y2hhbGxlbmdl"}"#,
            r#"{"rpId":""}"#,
            r#"{"rpId":"https://pickle.com"}"#,
            r#"{"rpId":"pickle.com/path"}"#,
            r#"{"rpId":"pickle.com:443"}"#,
            r#"{"rpId":7}"#,
        ] {
            assert!(
                PasskeyChallenge::from_options_json(bad, PASSKEY_RP_ID).is_err(),
                "should fail: {bad}"
            );
        }
    }

    #[test]
    fn reads_the_live_options_envelope() {
        // Exactly the shape `POST /api/login-sessions/passkey-options` answered on 2026-12-07.
        let body = format!(r#"{{"options":{}}}"#, OPTIONS);
        let challenge =
            PasskeyChallenge::from_options_response(body.as_bytes(), PASSKEY_RP_ID).unwrap();
        assert_eq!(challenge.domain, "pickle.com");
        assert_eq!(challenge.origin, "https://pickle.com");
        assert_eq!(challenge.challenge_id, None);
        assert!(challenge.request_options_json.contains("Y2hhbGxlbmdl"));
    }

    #[test]
    fn reads_bare_options_with_no_wrapper() {
        // What a person pastes straight from a capture: the request options themselves.
        let challenge =
            PasskeyChallenge::from_options_response(OPTIONS.as_bytes(), PASSKEY_RP_ID).unwrap();
        assert_eq!(challenge.domain, "pickle.com");
        assert_eq!(challenge.request_options_json, OPTIONS);
        // A bare foreign challenge is refused through the same path.
        let foreign = OPTIONS.replace("pickle.com", "evil.example");
        assert!(matches!(
            PasskeyChallenge::from_options_response(foreign.as_bytes(), PASSKEY_RP_ID),
            Err(PasskeyError::WrongRelyingParty { .. })
        ));
    }

    #[test]
    fn reads_a_wrapped_options_response_with_a_challenge_id() {
        let body = format!(
            r#"{{"status_code":200,"challenge_id":"chal-1","public_key_credential_request_options":{}}}"#,
            serde_json::to_string(OPTIONS).unwrap()
        );
        let challenge =
            PasskeyChallenge::from_options_response(body.as_bytes(), PASSKEY_RP_ID).unwrap();
        assert_eq!(challenge.challenge_id.as_deref(), Some("chal-1"));
        assert_eq!(challenge.origin, "https://pickle.com");
    }

    #[test]
    fn reads_a_nested_data_envelope_and_an_object_of_options() {
        let body = format!(
            r#"{{"data":{{"challenge_id":"chal-2","public_key_credential_request_options":{}}}}}"#,
            OPTIONS
        );
        let challenge =
            PasskeyChallenge::from_options_response(body.as_bytes(), PASSKEY_RP_ID).unwrap();
        assert_eq!(challenge.challenge_id.as_deref(), Some("chal-2"));
        assert!(challenge.request_options_json.contains("Y2hhbGxlbmdl"));
    }

    #[test]
    fn a_response_that_disagrees_with_its_own_options_is_refused() {
        let body = format!(
            r#"{{"rp_id":"evil.example","public_key_credential_request_options":{}}}"#,
            serde_json::to_string(OPTIONS).unwrap()
        );
        assert!(matches!(
            PasskeyChallenge::from_options_response(body.as_bytes(), PASSKEY_RP_ID),
            Err(PasskeyError::WrongRelyingParty { .. })
        ));
        let body = format!(
            r#"{{"origin":"https://evil.example","public_key_credential_request_options":{}}}"#,
            serde_json::to_string(OPTIONS).unwrap()
        );
        assert!(matches!(
            PasskeyChallenge::from_options_response(body.as_bytes(), PASSKEY_RP_ID),
            Err(PasskeyError::WrongRelyingParty { .. })
        ));
        let body = format!(
            r#"{{"data":{{"domain":"evil.example","public_key_credential_request_options":{}}}}}"#,
            serde_json::to_string(OPTIONS).unwrap()
        );
        assert!(matches!(
            PasskeyChallenge::from_options_response(body.as_bytes(), PASSKEY_RP_ID),
            Err(PasskeyError::WrongRelyingParty { .. })
        ));
    }

    #[test]
    fn a_response_without_options_is_refused() {
        for body in [r#"{}"#, r#"{"challenge_id":"x"}"#, r#"{"data":{}}"#] {
            assert!(
                PasskeyChallenge::from_options_response(body.as_bytes(), PASSKEY_RP_ID).is_err(),
                "should fail: {body}"
            );
        }
    }

    #[test]
    fn accepts_a_credential_from_the_helper() {
        let credential = r#"{"id":"cred-1","rawId":"cred-1","type":"public-key","response":{"clientDataJSON":"e30","authenticatorData":"AA","signature":"BB","userHandle":"CC"}}"#;
        let value = credential_body_value(credential).unwrap();
        assert_eq!(value["id"], "cred-1");
        assert!(value["response"].is_object());
    }

    #[test]
    fn reports_the_platform_authenticator_not_the_cable() {
        // A caBLE helper stamps the transport; Pickle's app-registered passkeys all live on the
        // phone's platform authenticator, and the signature does not cover this field.
        let credential = r#"{"id":"cred-1","rawId":"cred-1","type":"public-key","authenticatorAttachment":"cross-platform","response":{"clientDataJSON":"e30","authenticatorData":"AA","signature":"BB","userHandle":"CC"}}"#;
        let value = credential_body_value(credential).unwrap();
        assert_eq!(value["authenticatorAttachment"], "platform");
    }

    #[test]
    fn refuses_a_credential_that_is_not_one() {
        for bad in [
            "",
            "  ",
            "not json",
            r#"{"id":"cred-1"}"#,
            r#"{"id":"","response":{}}"#,
            r#"{"id":"cred-1","response":7}"#,
            r#"["cred-1"]"#,
        ] {
            assert!(credential_body_value(bad).is_err(), "should fail: {bad}");
        }
    }
}
