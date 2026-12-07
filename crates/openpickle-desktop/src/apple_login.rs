//! Terminal sign-in helpers for Apple identityToken and independent session token import.

use std::io::{self, BufRead};
use std::path::Path;

use openpickle_api::stytch::{StytchConfig, inspect_apple_identity_token};
use openpickle_api::{ClientOptions, PickleClient, SocialLoginOutcome};
use openpickle_desktop::store::{Session, Store};

fn flag_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    for (idx, arg) in args.iter().enumerate() {
        if let Some(val) = arg.strip_prefix(&prefix) {
            return Some(val);
        }
        if arg == name {
            return args.get(idx + 1).map(String::as_str);
        }
    }
    None
}

fn read_value_or_file(raw: &str) -> Result<String, Box<dyn std::error::Error>> {
    let trimmed = raw.trim();
    if trimmed == "-" {
        let mut buf = String::new();
        io::stdin().lock().read_line(&mut buf)?;
        return Ok(buf.trim().to_owned());
    }
    if Path::new(trimmed).is_file() {
        return Ok(std::fs::read_to_string(trimmed)?.trim().to_owned());
    }
    Ok(trimmed.to_owned())
}

pub fn run_apple(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    let opened_console = crate::kakao_login::open_console();
    let result = run_apple_inner(args);
    #[cfg(windows)]
    if opened_console {
        eprintln!("Press Enter to close this window.");
        io::stdin().read_line(&mut String::new()).ok();
    }
    result
}

fn run_apple_inner(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open()?;
    let _claim = store
        .claim()?
        .ok_or("Quit OpenPickle before signing in from the terminal")?;

    let token_raw = match flag_value(args, "--identity-token") {
        Some(v) => read_value_or_file(v)?,
        None => {
            eprintln!("Paste Apple identityToken (eyJ...) and press Enter:");
            let mut buf = String::new();
            io::stdin().lock().read_line(&mut buf)?;
            buf.trim().to_owned()
        }
    };
    let nonce = match flag_value(args, "--nonce") {
        Some(v) => {
            let val = read_value_or_file(v)?;
            (!val.is_empty()).then_some(val)
        }
        None => None,
    };

    let stytch_cfg = StytchConfig::from_env();
    let info = inspect_apple_identity_token(&token_raw)?;
    if info.seconds_until_expiry <= 0 {
        return Err(
            "Apple identityToken is already expired; capture a fresh token and try again.".into(),
        );
    }
    if !info
        .audiences
        .iter()
        .any(|a| a == &stytch_cfg.app_identifier)
    {
        return Err(format!(
            "Apple identityToken audience ({:?}) does not match expected app identifier `{}`.",
            info.audiences, stytch_cfg.app_identifier
        )
        .into());
    }
    if info.has_nonce && nonce.is_none() {
        eprintln!(
            "Warning: identityToken carries a `nonce` claim; Stytch will likely reject it without `--nonce <NONCE|FILE>`."
        );
    }

    let device_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let client = PickleClient::new(ClientOptions {
        device_id: Some(device_id.clone()),
        ..Default::default()
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome = runtime.block_on(async {
        let session_jwt = client
            .authenticate_stytch_apple_id_token(&stytch_cfg, &token_raw, nonce.as_deref())
            .await?;
        client
            .login_with_stytch_session(&session_jwt)
            .await
            .map_err(|err| -> Box<dyn std::error::Error> {
                format!("Pickle Apple login failed: {err}").into()
            })
    })?;

    let SocialLoginOutcome::Issued(issued) = outcome else {
        return Err("Apple sign-in requires phone verification on Pickle iOS first.".into());
    };
    store.start_session(&Session {
        login_session_token: issued.login_session_token,
        device_id,
    })?;
    println!(
        "{}",
        serde_json::json!({ "user_id": issued.user_id, "expires_at": issued.expires_at })
    );
    Ok(())
}

pub fn run_token(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    let opened_console = crate::kakao_login::open_console();
    let result = run_token_inner(args);
    #[cfg(windows)]
    if opened_console {
        eprintln!("Press Enter to close this window.");
        io::stdin().read_line(&mut String::new()).ok();
    }
    result
}

fn run_token_inner(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open()?;
    let _claim = store
        .claim()?
        .ok_or("Quit OpenPickle before signing in from the terminal")?;

    let token_raw = match flag_value(args, "--token") {
        Some(v) => read_value_or_file(v)?,
        None => {
            eprintln!("Paste an independent Pickle login_session_token (ls_...) and press Enter:");
            let mut buf = String::new();
            io::stdin().lock().read_line(&mut buf)?;
            buf.trim().to_owned()
        }
    };
    if token_raw.is_empty() {
        return Err("Empty login_session_token.".into());
    }

    let device_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let client = PickleClient::new(ClientOptions {
        device_id: Some(device_id.clone()),
        ..Default::default()
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let refreshed = runtime.block_on(client.refresh_login_session(&token_raw))?;
    store.start_session(&Session {
        login_session_token: refreshed.login_session_token,
        device_id,
    })?;
    println!(
        "{}",
        serde_json::json!({ "status": "ok", "expires_at": refreshed.expires_at })
    );
    Ok(())
}
