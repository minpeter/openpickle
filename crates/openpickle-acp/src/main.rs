use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use openpickle_acp::acp::serve_io;
use openpickle_acp::driver::{DriverConfig, PickleAcpDriver};
use openpickle_acp::format::normalize_phone;
use openpickle_acp::kakao_callback::{
    normalize_callback_input, normalize_redirect_input, open_browser,
};
use openpickle_acp::store::{AcpSession, SessionStore};
use openpickle_acp::t3::{default_t3_settings_path, register_in_t3_settings};
use openpickle_api::kakao::KakaoConfig;
use openpickle_api::passkey::{PASSKEY_RP_ID, PasskeyChallenge};
use openpickle_api::stytch::{StytchConfig, StytchOAuthProvider};
use openpickle_api::{
    ClientOptions, ClientProfile, Credentials, KakaoLoginOutcome, PickleClient, SocialLoginOutcome,
    resolve_backend_endpoints,
};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = run(args).await {
        eprintln!("openpickle-acp: {err}");
        std::process::exit(1);
    }
}

async fn run(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    match args.first().map(String::as_str) {
        None | Some("serve") => {
            let store = SessionStore::open_default()?;
            let driver = Arc::new(PickleAcpDriver::new(DriverConfig::from_env(store)));
            let stdin = tokio::io::BufReader::new(tokio::io::stdin());
            let stdout = tokio::io::stdout();
            serve_io(driver, stdin, stdout).await?;
            Ok(())
        }
        Some("--version" | "-V" | "version") => {
            println!("openpickle-acp {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help" | "-h" | "help") => {
            print_help();
            Ok(())
        }
        Some("login") => cmd_login(&args[1..]).await,
        Some("kakao-callback" | "oauth-callback") => cmd_kakao_callback(&args[1..]),
        Some("status") => cmd_status().await,
        Some("doctor") => cmd_doctor().await,
        Some("logout") => {
            let store = SessionStore::open_default()?;
            store.clear()?;
            println!("Signed out of OpenPickle ACP.");
            Ok(())
        }
        Some("install-t3") => cmd_install_t3(&args[1..]),
        Some(other) => Err(format!("unknown subcommand `{other}` (run with --help)").into()),
    }
}

fn print_help() {
    println!(
        "\
openpickle-acp {} — Native Rust ACP v1 server for Pickle (T3 Code / Zed / Omarchy)

USAGE:
  openpickle-acp [serve]                                             Run ACP v1 JSON-RPC 2.0 server on stdio
  openpickle-acp login [--method passkey|google|kakao|sms|apple]     Sign in and save an independent ACP session
      passkey: [--challenge-json <FILE|JSON>] [--credential-json <FILE|JSON>]  Fetch or accept a challenge, then sign in
      passkey: --no-fetch-challenge  Never call passkey-options; always paste the challenge
      passkey: --debug-log <FILE>  Append a JSONL trace of the sign-in (shapes and reason codes, no assertion values)
      apple: --identity-token <JWT|FILE> [--nonce <NONCE|FILE>]  Exchange a native Apple token captured from the app's own sign-in
  openpickle-acp status                      Verify session and list synced Pickle rooms
  openpickle-acp doctor                      Check backend resolver, build, Omarchy & T3 Code
  openpickle-acp logout                      Remove saved ACP session
  openpickle-acp install-t3 [OPTIONS]        Register openpickle-acp in T3 Code settings.json

INSTALL-T3 OPTIONS:
  --settings <PATH>    Path to T3 Code settings.json (default: $T3CODE_HOME/userdata/settings.json)
  --bin-path <PATH>    Executable path to register (default: current binary)
  --unregister         Remove pickle-acp from T3 Code settings.json
  --dry-run            Preview changes without modifying settings.json",
        env!("CARGO_PKG_VERSION")
    );
}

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

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn prompt_line(prompt: &str) -> io::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

async fn cmd_login(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let method = flag_value(args, "--method").unwrap_or("sms");
    let store = SessionStore::open_default()?;
    let base_url = std::env::var("PICKLE_API_URL")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());

    match method {
        "sms" => {
            let raw_phone = match flag_value(args, "--phone") {
                Some(p) => p.to_owned(),
                None => prompt_line("Phone number (e.g. 010-1234-5678 or +821012345678): ")?,
            };
            let phone = normalize_phone(&raw_phone)
                .ok_or("Invalid phone number. Use e.g. 010-1234-5678 or +821012345678.")?;
            let device_id = uuid::Uuid::new_v4().to_string().to_uppercase();
            let client = PickleClient::new(ClientOptions {
                credentials: Credentials::SignedOut,
                device_id: Some(device_id.clone()),
                profile: ClientProfile::from_env(),
                base_url: base_url.clone(),
                ..Default::default()
            })?;

            match client.request_phone_code(&phone, None, None).await {
                Ok(requested) => {
                    println!(
                        "Sent 6-digit verification code to {phone} (expires in {}s).",
                        requested.expires_in
                    );
                    let raw_code = prompt_line("6-digit SMS code: ")?;
                    let code: String = raw_code.chars().filter(char::is_ascii_digit).collect();
                    if code.len() != 6 {
                        return Err("Verification code must be 6 digits.".into());
                    }
                    let issued = client
                        .verify_phone_code(&requested.pending_id, &code)
                        .await?;
                    store.save(&AcpSession {
                        login_session_token: issued.login_session_token,
                        access_token: Some(issued.login_session_jwt),
                        expires_at: Some(issued.expires_at.clone()),
                        user_id: Some(issued.user_id.clone()),
                        device_id,
                        base_url,
                    })?;
                    println!(
                        "Signed in to Pickle as {} (session expires {}).",
                        issued.user_id, issued.expires_at
                    );
                    Ok(())
                }
                Err(err) if err.api().is_some_and(|api| api.is_phone_taken_kakao()) => {
                    println!(
                        "This phone number is linked to a Kakao sign-in (409 phone_taken)."
                    );
                    println!("Switching to Kakao OAuth sign-in...");
                    login_kakao(&store, base_url).await
                }
                Err(err) if err.api().is_some_and(|api| api.is_phone_taken()) => {
                    Err(
                        "This phone number is linked to a social sign-in (409 phone_taken). For Apple-created accounts, add a Passkey in Pickle iOS (계정 보호 → 패스키 추가) and run `openpickle-acp login --method passkey`; otherwise try `--method google` or `--method kakao`."
                            .into(),
                    )
                }
                Err(err) => Err(err.into()),
            }
        }
        "passkey" => login_passkey(&store, base_url, args).await,
        "kakao" => login_kakao(&store, base_url).await,
        "apple" => login_apple(&store, base_url, args).await,
        "google" => login_stytch(&store, base_url, StytchOAuthProvider::Google).await,
        other => Err(format!(
            "unsupported login method `{other}` (use `passkey`, `google`, `kakao`, `sms`, or `apple`)"
        )
        .into()),
    }
}

async fn login_kakao(
    store: &SessionStore,
    base_url: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = KakaoConfig::default();
    if let Ok(val) = std::env::var("PICKLE_KAKAO_CLIENT_ID")
        && !val.trim().is_empty()
    {
        config.redirect_uri = format!("kakao{}://oauth", val.trim());
        config.client_id = val.trim().to_owned();
    }
    if let Ok(val) = std::env::var("PICKLE_KAKAO_REDIRECT_URI")
        && !val.trim().is_empty()
    {
        config.redirect_uri = val.trim().to_owned();
    }

    let device_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let client = PickleClient::new(ClientOptions {
        credentials: Credentials::SignedOut,
        device_id: Some(device_id.clone()),
        profile: ClientProfile::from_env(),
        base_url: base_url.clone(),
        ..Default::default()
    })?;
    let pending = client.request_kakao_authorize_url(&config)?;

    #[cfg(target_os = "linux")]
    let guard = openpickle_acp::kakao_callback::linux::CallbackGuard::start(&config).ok();

    println!("Open this URL in your browser to sign in with Kakao:\n");
    println!("  {}\n", pending.url);
    if open_browser(&pending.url) {
        println!("Opened browser automatically.");
    }
    println!(
        "Waiting for redirect ({}) — or paste the redirect URL / code here and press Enter:",
        config.redirect_uri
    );

    let (stdin_tx, mut stdin_rx) = tokio::sync::oneshot::channel::<String>();
    std::thread::spawn(move || {
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line).is_ok() {
            let _ = stdin_tx.send(line);
        }
    });

    #[cfg(target_os = "linux")]
    let has_callback_listener = guard.is_some();
    #[cfg(not(target_os = "linux"))]
    let has_callback_listener = false;

    let mut stdin_open = true;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);

    let raw_input = loop {
        #[cfg(target_os = "linux")]
        if let Some(ref g) = guard
            && let Some(url) = g.try_recv()
        {
            println!("Received browser callback automatically.");
            break url;
        }
        if stdin_open {
            match stdin_rx.try_recv() {
                Ok(line) if !line.trim().is_empty() => break line,
                Ok(_) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    stdin_open = false;
                    if !has_callback_listener {
                        return Err("Kakao sign-in cancelled (stdin closed).".into());
                    }
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Timed out waiting for Kakao OAuth callback.".into());
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    };

    #[cfg(target_os = "linux")]
    drop(guard);

    let normalized = normalize_callback_input(&raw_input, &config);
    let code = config.parse_code(&normalized)?;
    let id_token = client
        .exchange_kakao_code(&config, &code, &pending.verifier)
        .await?;
    let outcome = client.login_with_kakao_id_token(&id_token).await?;
    let KakaoLoginOutcome::Issued(issued) = outcome else {
        return Err(
            "Kakao sign-in requires phone verification. Run `openpickle-acp login --method sms` instead."
                .into(),
        );
    };

    store.save(&AcpSession {
        login_session_token: issued.login_session_token,
        access_token: Some(issued.login_session_jwt),
        expires_at: Some(issued.expires_at.clone()),
        user_id: Some(issued.user_id.clone()),
        device_id,
        base_url,
    })?;
    println!(
        "Signed in to Pickle via Kakao as {} (session expires {}).",
        issued.user_id, issued.expires_at
    );
    Ok(())
}

/// Signs in with Apple. With `--identity-token <JWT|FILE>` it exchanges a native token the
/// caller captured from the iOS app's own Apple sign-in — the only working path, since Pickle
/// never registered the Stytch Return URL on its Apple Services ID and Apple refuses the web
/// flow (`invalid_request`). Without it, falls back to the (currently broken) web flow.
async fn login_apple(
    store: &SessionStore,
    base_url: Option<String>,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(token_arg) = flag_value(args, "--identity-token") else {
        return login_stytch(store, base_url, StytchOAuthProvider::Apple).await;
    };
    let identity_token = read_token_argument(token_arg, "--identity-token")?;
    let nonce = match flag_value(args, "--nonce") {
        Some(nonce_arg) => Some(read_nonce_argument(nonce_arg, "--nonce")?),
        None => None,
    };
    let info = openpickle_api::stytch::inspect_apple_identity_token(&identity_token)?;
    let debug = debug_log_path(args);
    debug_log(
        &debug,
        "apple_login_start",
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "build_mark": option_env!("OPENPICKLE_BUILD_MARK").unwrap_or("unmarked"),
            "audiences": info.audiences,
            "seconds_until_expiry": info.seconds_until_expiry,
            "jwt_has_nonce": info.has_nonce,
            "nonce_supplied": nonce.is_some(),
        }),
    );
    if info.has_nonce && nonce.is_none() {
        eprintln!(
            "Warning: identityToken carries a `nonce` claim, so Stytch will likely reject it without `--nonce <NONCE|FILE>`."
        );
    }
    if !info
        .audiences
        .iter()
        .any(|aud| aud == openpickle_api::stytch::STYTCH_APP_IDENTIFIER)
    {
        eprintln!(
            "Warning: token audience {:?} is not `{}`; Stytch will likely refuse it.",
            info.audiences,
            openpickle_api::stytch::STYTCH_APP_IDENTIFIER
        );
    }
    if info.seconds_until_expiry <= 0 {
        return Err(
            "this identityToken is already expired; capture a fresh one from the app's Apple sign-in"
                .into(),
        );
    }
    if info.seconds_until_expiry < 120 {
        eprintln!(
            "Warning: identityToken expires in {}s — submit it now.",
            info.seconds_until_expiry
        );
    }

    let config = StytchConfig::from_env();
    let device_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let client = PickleClient::new(ClientOptions {
        credentials: Credentials::SignedOut,
        device_id: Some(device_id.clone()),
        profile: ClientProfile::from_env(),
        base_url: base_url.clone(),
        ..Default::default()
    })?;
    println!("Exchanging the Apple identity token with Stytch...");
    let session_jwt = client
        .authenticate_stytch_apple_id_token(&config, &identity_token, nonce.as_deref())
        .await;
    match &session_jwt {
        Ok(_) => debug_log(
            &debug,
            "stytch_outcome",
            serde_json::json!({"result": "session_jwt"}),
        ),
        Err(err) => debug_log(
            &debug,
            "stytch_outcome",
            serde_json::json!({"result": "error", "message": err.to_string()}),
        ),
    }
    let session_jwt = session_jwt?;
    let outcome = client.login_with_stytch_session(&session_jwt).await;
    match &outcome {
        Ok(SocialLoginOutcome::Issued(_)) => {
            debug_log(&debug, "outcome", serde_json::json!({"result": "issued"}))
        }
        Ok(SocialLoginOutcome::PhoneVerificationRequired { .. }) => debug_log(
            &debug,
            "outcome",
            serde_json::json!({"result": "phone_verification_required"}),
        ),
        Err(err) => {
            let mut fields = serde_json::json!({"result": "error", "message": err.to_string()});
            if let openpickle_api::Error::Api(api) = err {
                fields["status"] = api.status.into();
                fields["detail"] = api.detail.as_deref().map(machine_detail).into();
            }
            debug_log(&debug, "outcome", fields);
        }
    }
    let outcome = outcome?;
    let SocialLoginOutcome::Issued(issued) = outcome else {
        return Err(
            "Apple account was not linked to an existing Pickle account (phone_verification_required). Make sure the token came from the same Apple ID as on your phone."
                .into(),
        );
    };
    store.save(&AcpSession {
        login_session_token: issued.login_session_token,
        access_token: Some(issued.login_session_jwt),
        expires_at: Some(issued.expires_at.clone()),
        user_id: Some(issued.user_id.clone()),
        device_id,
        base_url,
    })?;
    println!(
        "Signed in to Pickle via Apple as {} (session expires {}).",
        issued.user_id, issued.expires_at
    );
    Ok(())
}

/// A token flag value: the JWT itself, or a path to a file holding it.
fn read_token_argument(value: &str, flag: &str) -> Result<String, Box<dyn std::error::Error>> {
    let trimmed = value.trim();
    if trimmed.split('.').count() == 3 && !trimmed.chars().any(char::is_whitespace) {
        return Ok(trimmed.to_owned());
    }
    let path = PathBuf::from(trimmed);
    if path.is_file() {
        let meta = std::fs::metadata(&path)?;
        if meta.len() > 64 * 1024 {
            return Err(format!(
                "{flag} `{trimmed}` is {} bytes; a JWT is far smaller",
                meta.len()
            )
            .into());
        }
        return Ok(std::fs::read_to_string(path)?.trim().to_owned());
    }
    Err(format!(
        "{flag} ({} bytes) is neither a JWT (three dot-separated segments) nor a readable file",
        trimmed.len()
    )
    .into())
}

/// A nonce flag value: a raw nonce string, or a path to a file holding it.
fn read_nonce_argument(value: &str, flag: &str) -> Result<String, Box<dyn std::error::Error>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag} must not be empty").into());
    }
    let path = PathBuf::from(trimmed);
    if path.is_file() {
        let meta = std::fs::metadata(&path)?;
        if meta.len() > 8 * 1024 {
            return Err(format!(
                "{flag} `{trimmed}` is {} bytes; a nonce is far smaller",
                meta.len()
            )
            .into());
        }
        let contents = std::fs::read_to_string(path)?.trim().to_owned();
        if contents.is_empty() {
            return Err(format!("{flag} file `{trimmed}` is empty").into());
        }
        return Ok(contents);
    }
    Ok(trimmed.to_owned())
}

async fn login_stytch(
    store: &SessionStore,
    base_url: Option<String>,
    provider: StytchOAuthProvider,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = StytchConfig::from_env();
    let device_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let client = PickleClient::new(ClientOptions {
        credentials: Credentials::SignedOut,
        device_id: Some(device_id.clone()),
        profile: ClientProfile::from_env(),
        base_url: base_url.clone(),
        ..Default::default()
    })?;
    let pending = client.request_stytch_authorize_url(&config, provider)?;

    #[cfg(target_os = "linux")]
    let guard =
        openpickle_acp::kakao_callback::linux::CallbackGuard::start_for_scheme(config.scheme())
            .ok();

    let label = provider.display_name();
    println!("Open this URL in your browser to sign in with {label}:\n");
    println!("  {}\n", pending.url);
    if open_browser(&pending.url) {
        println!("Opened browser automatically.");
    }
    println!(
        "Waiting for redirect ({}) — or paste the redirect URL / token here and press Enter:",
        config.redirect_uri
    );

    let (stdin_tx, mut stdin_rx) = tokio::sync::oneshot::channel::<String>();
    std::thread::spawn(move || {
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line).is_ok() {
            let _ = stdin_tx.send(line);
        }
    });

    #[cfg(target_os = "linux")]
    let has_callback_listener = guard.is_some();
    #[cfg(not(target_os = "linux"))]
    let has_callback_listener = false;

    let mut stdin_open = true;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);

    let raw_input = loop {
        #[cfg(target_os = "linux")]
        if let Some(ref g) = guard
            && let Some(url) = g.try_recv()
        {
            println!("Received browser callback automatically.");
            break url;
        }
        if stdin_open {
            match stdin_rx.try_recv() {
                Ok(line) if !line.trim().is_empty() => break line,
                Ok(_) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    stdin_open = false;
                    if !has_callback_listener {
                        return Err(format!("{label} sign-in cancelled (stdin closed).").into());
                    }
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("Timed out waiting for {label} OAuth callback.").into());
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    };

    #[cfg(target_os = "linux")]
    drop(guard);

    let normalized = normalize_redirect_input(&raw_input, &config.redirect_uri);
    let oauth_token = config.parse_token(&normalized)?;
    let session_jwt = client
        .exchange_stytch_token(&config, &oauth_token, &pending.verifier)
        .await?;
    let outcome = client.login_with_stytch_session(&session_jwt).await?;
    let SocialLoginOutcome::Issued(issued) = outcome else {
        return Err(format!(
            "{label} account was not linked to an existing Pickle account (phone_verification_required). Make sure you signed in with the same {label} account used on your phone."
        )
        .into());
    };

    store.save(&AcpSession {
        login_session_token: issued.login_session_token,
        access_token: Some(issued.login_session_jwt),
        expires_at: Some(issued.expires_at.clone()),
        user_id: Some(issued.user_id.clone()),
        device_id,
        base_url,
    })?;
    println!(
        "Signed in to Pickle via {label} as {} (session expires {}).",
        issued.user_id, issued.expires_at
    );
    Ok(())
}

fn find_passkey_helper() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("OPENPICKLE_PASSKEY_BIN")
        && !explicit.trim().is_empty()
    {
        let p = PathBuf::from(explicit.trim());
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("openpickle-passkey");
        if sibling.exists() {
            return Some(sibling);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("openpickle-passkey");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Signs in with a Passkey added in the Pickle iOS app.
///
/// The challenge is fetched from `passkey-options` when the network is allowed to, and can always
/// be supplied instead (`--challenge-json`); the credential is supplied by the helper or by the
/// person (`--credential-json`). Either way the challenge is validated offline against the
/// expected relying party before the helper signs anything.
async fn login_passkey(
    store: &SessionStore,
    base_url: Option<String>,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let expected_rp_id = PASSKEY_RP_ID;
    let device_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let client = PickleClient::new(ClientOptions {
        credentials: Credentials::SignedOut,
        device_id: Some(device_id.clone()),
        profile: ClientProfile::from_env(),
        base_url: base_url.clone(),
        ..Default::default()
    })?;

    let debug = debug_log_path(args);
    debug_log(
        &debug,
        "passkey_login_start",
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "build_mark": option_env!("OPENPICKLE_BUILD_MARK").unwrap_or("unmarked"),
        }),
    );

    // Every path ends in the same parser: the endpoint's `{"options": …}` envelope, a wrapped
    // capture, and the raw request options all go through `from_options_response`.
    let (challenge_source, challenge) = match flag_value(args, "--challenge-json") {
        Some(path_or_inline) => (
            "flag",
            PasskeyChallenge::from_options_response(
                read_json_argument(path_or_inline, "--challenge-json")?.as_bytes(),
                expected_rp_id,
            )?,
        ),
        None if has_flag(args, "--no-fetch-challenge") => {
            print_passkey_paste_instructions(expected_rp_id);
            println!("Paste WebAuthn request options JSON (or a path to a file holding it):");
            (
                "paste_no_fetch",
                PasskeyChallenge::from_options_response(
                    read_json_argument(&prompt_line("> ")?, "--challenge-json")?.as_bytes(),
                    expected_rp_id,
                )?,
            )
        }
        None => match client.start_passkey_auth().await {
            Ok(fetched) => ("fetch", fetched),
            Err(err) => {
                eprintln!("Could not fetch a challenge: {err}");
                if let openpickle_api::Error::Api(api) = &err
                    && api.status == 403
                {
                    eprintln!(
                        "403 from Pickle's edge: this network is treated as an automated client.\n\
                         Fall back to the options from the app, or run this from a network Pickle\n\
                         lets through (`--challenge-json`)."
                    );
                }
                println!("Paste WebAuthn request options JSON (or a path to a file holding it):");
                (
                    "paste_after_fetch_failure",
                    PasskeyChallenge::from_options_response(
                        read_json_argument(&prompt_line("> ")?, "--challenge-json")?.as_bytes(),
                        expected_rp_id,
                    )?,
                )
            }
        },
    };
    let challenge_id = challenge.challenge_id.clone();
    if let Some(id) = &challenge_id {
        eprintln!("Server challenge id: {id}");
    }
    debug_log(
        &debug,
        "challenge",
        serde_json::json!({
            "source": challenge_source,
            "domain": challenge.domain,
            "origin": challenge.origin,
            "has_challenge_id": challenge_id.is_some(),
        }),
    );
    let challenge_ts = std::time::Instant::now();
    eprintln!(
        "Challenge accepted for rpId `{}`; the assertion will be made for {}.",
        challenge.domain, challenge.origin
    );

    let credential_json = if let Some(explicit) = flag_value(args, "--credential-json") {
        let json = read_json_argument(explicit, "--credential-json")?;
        debug_log(&debug, "credential", credential_meta("flag", &json));
        json
    } else if let Some(helper) = find_passkey_helper() {
        let transport = flag_value(args, "--transport").unwrap_or("auto");
        warn_if_no_passkey_transport(&helper);
        let mut cmd = std::process::Command::new(&helper);
        cmd.arg("--origin")
            .arg(&challenge.origin)
            .arg("--expected-rp-id")
            .arg(&challenge.domain)
            .arg("--transport")
            .arg(transport);
        if let Some(svg) = flag_value(args, "--qr-svg") {
            cmd.arg("--qr-svg").arg(svg);
        }
        if let Some(html) = flag_value(args, "--qr-html") {
            cmd.arg("--qr-html").arg(html);
        }
        if has_flag(args, "--open-qr")
            || (!has_flag(args, "--no-open-qr")
                && (std::env::var_os("WAYLAND_DISPLAY").is_some()
                    || std::env::var_os("DISPLAY").is_some()))
        {
            cmd.arg("--open-qr");
        }
        if has_flag(args, "--light-terminal") {
            cmd.arg("--light-terminal");
        }
        if let Some(timeout) = flag_value(args, "--timeout") {
            cmd.arg("--timeout").arg(timeout);
        }
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());

        let mut child = cmd.spawn().map_err(|err| {
            format!(
                "failed to launch Passkey helper {}: {err}",
                helper.display()
            )
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(challenge.request_options_json.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(format!("Passkey helper exited with status {}", output.status).into());
        }
        let json = String::from_utf8(output.stdout)?.trim().to_owned();
        debug_log(&debug, "credential", credential_meta("helper", &json));
        json
    } else {
        println!(
            "`openpickle-passkey` helper binary not found in PATH or alongside openpickle-acp."
        );
        println!(
            "Passkey request options:\n{}\n",
            challenge.request_options_json
        );
        let json = prompt_line("Paste WebAuthn public_key_credential JSON: ")?;
        debug_log(&debug, "credential", credential_meta("paste", &json));
        json
    };

    let credential_json = credential_json.trim();
    if credential_json.is_empty() {
        return Err("Passkey sign-in produced an empty credential response.".into());
    }
    // Refuse a malformed credential here, so the message names the actual problem and nothing
    // leaves the machine.
    openpickle_api::passkey::validate_credential(credential_json)?;

    println!("Verifying the Passkey assertion with Pickle...");
    debug_log(
        &debug,
        "login_request",
        serde_json::json!({
            "path": "/api/login-sessions",
            "body_shape": {"kind": "passkey", "assertion": "<credential>", "challenge_id": challenge_id.is_some()},
            "seconds_since_challenge": challenge_ts.elapsed().as_secs(),
        }),
    );
    let outcome = client
        .login_with_passkey(credential_json, challenge_id.as_deref())
        .await;
    match &outcome {
        Ok(SocialLoginOutcome::Issued(_)) => {
            debug_log(&debug, "outcome", serde_json::json!({"result": "issued"}))
        }
        Ok(SocialLoginOutcome::PhoneVerificationRequired { .. }) => debug_log(
            &debug,
            "outcome",
            serde_json::json!({"result": "phone_verification_required"}),
        ),
        Err(err) => {
            let mut fields = serde_json::json!({"result": "error", "message": err.to_string()});
            if let openpickle_api::Error::Api(api) = err {
                fields["status"] = api.status.into();
                fields["detail"] = api.detail.as_deref().map(machine_detail).into();
            }
            debug_log(&debug, "outcome", fields);
        }
    }
    let outcome = outcome?;
    let SocialLoginOutcome::Issued(issued) = outcome else {
        return Err(
            "Pickle asked for phone verification instead of issuing a session (phone_verification_required). Make sure this Passkey was added inside your signed-in Pickle app (계정 보호 → 패스키 추가)."
                .into(),
        );
    };

    store.save(&AcpSession {
        login_session_token: issued.login_session_token,
        access_token: Some(issued.login_session_jwt),
        expires_at: Some(issued.expires_at.clone()),
        user_id: Some(issued.user_id.clone()),
        device_id,
        base_url,
    })?;
    println!(
        "Signed in to Pickle via Passkey as {} (session expires {}).",
        issued.user_id, issued.expires_at
    );
    Ok(())
}

/// `--debug-log <FILE>` (or `OPENPICKLE_ACP_DEBUG_LOG`): a JSONL trace of the sign-in for
/// diagnosing contract failures. Logs shapes and reason codes, never assertion values.
fn debug_log_path(args: &[String]) -> Option<PathBuf> {
    flag_value(args, "--debug-log")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("OPENPICKLE_ACP_DEBUG_LOG").map(PathBuf::from))
}

/// Appends one JSON line; logging never fails the command.
fn debug_log(path: &Option<PathBuf>, event: &str, mut fields: serde_json::Value) {
    let Some(path) = path else { return };
    fields["event"] = event.into();
    fields["ts"] = chrono::Utc::now().to_rfc3339().into();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file
            .metadata()
            .and_then(|_| file.set_permissions(std::fs::Permissions::from_mode(0o600)));
    }
    let mut writer = std::io::BufWriter::new(file);
    let _ = writeln!(writer, "{fields}");
}

/// The credential's shape for the debug log: key names and sizes only, never values.
fn credential_meta(source: &str, credential_json: &str) -> serde_json::Value {
    let parsed = serde_json::from_str::<serde_json::Value>(credential_json.trim()).ok();
    let keys = parsed
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .map(|o| o.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let response_keys = parsed
        .as_ref()
        .and_then(|v| v.get("response"))
        .and_then(serde_json::Value::as_object)
        .map(|o| o.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let attachment = parsed
        .as_ref()
        .and_then(|v| v.get("authenticatorAttachment"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    serde_json::json!({
        "source": source,
        "bytes": credential_json.len(),
        "keys": keys,
        "response_keys": response_keys,
        "authenticator_attachment": attachment,
    })
}

/// A server `detail` is expected to be a short reason code; anything else is logged by size so
/// a chatty or hostile body can't smuggle prose into the log.
fn machine_detail(detail: &str) -> serde_json::Value {
    if detail.len() <= 64
        && detail
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        detail.to_owned().into()
    } else {
        format!("<unusual {}B>", detail.len()).into()
    }
}

/// Warns when the helper has nowhere to send the ceremony: a QR (caBLE) needs Bluetooth, the
/// other transport a plugged-in FIDO2 key. Without either, waiting on the helper is pointless.
fn warn_if_no_passkey_transport(helper: &Path) {
    let Ok(output) = std::process::Command::new(helper).arg("--check").output() else {
        return;
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return;
    };
    let bluetooth = json
        .get("hybrid_bluetooth")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let usb = json
        .get("usb_hid_devices")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    if !bluetooth && usb == 0 {
        eprintln!(
            "No Bluetooth adapter and no USB FIDO2 key found: the helper has no way to reach an\n\
             authenticator. Supply --credential-json, or run this where one is available."
        );
    }
}

fn print_passkey_paste_instructions(expected_rp_id: &str) {
    println!(
        "Step 1. Supply the Passkey challenge.\n\
         Pass the WebAuthn request options yourself (a JSON file, or the JSON), for example from\n\
         the Pickle app or a capture you made:\n\
         \n    openpickle-acp login --method passkey --challenge-json challenge.json\n\
         \n\
         The challenge must name rpId `{expected_rp_id}`; anything else is refused."
    );
}

/// A JSON flag value or pasted line: either the JSON itself or a path to a file holding it.
fn read_json_argument(value: &str, flag: &str) -> Result<String, Box<dyn std::error::Error>> {
    let trimmed = value.trim();
    if trimmed.starts_with('{') {
        return Ok(trimmed.to_owned());
    }
    let path = PathBuf::from(trimmed);
    if !path.exists() {
        return Err(
            format!("{flag} `{trimmed}` is neither a JSON object nor a readable file").into(),
        );
    }
    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() {
        return Err(format!("{flag} `{trimmed}` is not a file").into());
    }
    if meta.len() > 64 * 1024 {
        return Err(format!(
            "{flag} `{trimmed}` is {} bytes; WebAuthn JSON is far smaller",
            meta.len()
        )
        .into());
    }
    Ok(std::fs::read_to_string(path)?)
}

fn cmd_kakao_callback(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let Some(url) = args.first() else {
        return Err("missing callback URL".into());
    };
    #[cfg(target_os = "linux")]
    {
        openpickle_acp::kakao_callback::linux::forward_callback(url)?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = url;
        Err("kakao-callback forwarding is only used on Linux".into())
    }
}

async fn cmd_status() -> Result<(), Box<dyn std::error::Error>> {
    let store = SessionStore::open_default()?;
    let driver = PickleAcpDriver::new(DriverConfig::from_env(store.clone()));
    let Some(client) = driver.build_client().map_err(|e| e.message)? else {
        println!("Not signed in. Run `openpickle-acp login`.");
        return Ok(());
    };
    let synced = client.sync().await?;
    println!("Signed in ({} synced rooms)", synced.rooms.len());
    if let Ok(ch) = client.get_character().await {
        println!(
            "Character: {} (Lv.{}, Energy {}%, Jellies {})",
            ch.name, ch.status.level, ch.status.energy_pct, ch.status.jelly_count
        );
    }
    for room in &synced.rooms {
        println!(
            "  - {} [{}] {} (unread={}, observer={}, role={})",
            room.room_id, room.kind, room.title, room.unread, room.observer, room.role
        );
    }
    println!("Session store: {}", store.session_path().display());
    Ok(())
}

async fn cmd_doctor() -> Result<(), Box<dyn std::error::Error>> {
    let profile = ClientProfile::from_env();
    println!("openpickle-acp {}", env!("CARGO_PKG_VERSION"));
    println!(
        "Client profile: v{} build {} ({}, {})",
        profile.app_version, profile.app_build, profile.platform, profile.timezone
    );

    match resolve_backend_endpoints(None).await {
        Ok(ep) => {
            println!(
                "Backend resolver: OK (released_build={}, character_api={})",
                ep.released_build.as_deref().unwrap_or("unknown"),
                ep.character_api.as_deref().unwrap_or("default")
            );
        }
        Err(err) => println!("Backend resolver: WARNING ({err})"),
    }

    let store = SessionStore::open_default()?;
    let session_exists = store.session_path().exists();
    println!(
        "ACP session: {} ({})",
        store.session_path().display(),
        if session_exists {
            "present"
        } else {
            "not signed in"
        }
    );

    if let Ok(settings) = default_t3_settings_path() {
        let state = if settings.exists() {
            let has_entry = std::fs::read_to_string(&settings)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("providerInstances")?.get("pickle-acp").cloned())
                .is_some();
            if has_entry {
                "registered"
            } else {
                "found, not registered (run `openpickle-acp install-t3`)"
            }
        } else {
            "not found"
        };
        println!("T3 Code settings: {} ({state})", settings.display());
    }

    let omarchy_candidates = [
        dirs::state_dir().map(|d| d.join("omarchy/current/theme/colors.toml")),
        dirs::config_dir().map(|d| d.join("omarchy/current/theme/colors.toml")),
    ];
    if let Some(found) = omarchy_candidates
        .into_iter()
        .flatten()
        .find(|p| p.exists())
    {
        println!("Omarchy theme: detected at {}", found.display());
    } else {
        println!("Omarchy theme: not detected (using default palette)");
    }

    Ok(())
}

fn cmd_install_t3(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let settings_path = match flag_value(args, "--settings") {
        Some(p) => PathBuf::from(p),
        None => default_t3_settings_path()?,
    };
    let bin_path = match flag_value(args, "--bin-path") {
        Some(p) => PathBuf::from(p),
        None => std::env::current_exe()?,
    };
    let unregister = has_flag(args, "--unregister");
    let dry_run = has_flag(args, "--dry-run");

    let res = register_in_t3_settings(&settings_path, &bin_path, unregister, dry_run)?;
    if dry_run {
        println!(
            "[dry-run] Would {} `{}` ({}) in {}",
            if unregister { "unregister" } else { "register" },
            res.provider_id,
            res.command_path.display(),
            res.settings_path.display()
        );
    } else if res.changed {
        println!(
            "{} `{}` -> {} in {}",
            if unregister {
                "Unregistered"
            } else {
                "Registered"
            },
            res.provider_id,
            res.command_path.display(),
            res.settings_path.display()
        );
        if let Some(backup) = res.backup_path {
            println!("Backup written to {}", backup.display());
        }
    } else {
        println!("No changes needed in {}.", res.settings_path.display());
    }
    Ok(())
}
