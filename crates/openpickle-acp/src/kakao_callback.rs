//! Kakao OAuth redirect normalization and Linux/Omarchy browser callback listener.

use std::io;
use std::process::Command;

use openpickle_api::kakao::{KAKAO_REDIRECT_URI, KakaoConfig};

/// Accepts both `<redirect_uri>?...` and `<redirect_uri>/?...` (as some desktop shells and
/// browsers append a trailing slash before the query string).
pub fn normalize_redirect_input(raw: &str, redirect_uri: &str) -> String {
    let trimmed = raw.trim();
    let slash_prefix = format!("{redirect_uri}/?");
    if let Some(query) = trimmed.strip_prefix(&slash_prefix) {
        return format!("{redirect_uri}?{query}");
    }
    trimmed.to_owned()
}

/// Accepts both `kakao<key>://oauth?code=...` and `kakao<key>://oauth/?code=...`.
pub fn normalize_callback_input(raw: &str, config: &KakaoConfig) -> String {
    normalize_redirect_input(raw, &config.redirect_uri)
}

pub fn kakao_scheme(config: &KakaoConfig) -> &str {
    config
        .redirect_uri
        .split_once(':')
        .map(|(scheme, _)| scheme)
        .unwrap_or_else(|| {
            KAKAO_REDIRECT_URI
                .split_once(':')
                .expect("default Kakao scheme")
                .0
        })
}

/// Attempts to open `url` in the user's default browser without blocking.
pub fn open_browser(url: &str) -> bool {
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    const DESKTOP_NAME: &str = "openpickle-acp-oauth.desktop";
    const MAX_CALLBACK_BYTES: u64 = 4096;

    pub fn socket_path() -> PathBuf {
        if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
            && !runtime.trim().is_empty()
        {
            return PathBuf::from(runtime.trim()).join("openpickle-acp-oauth.sock");
        }
        std::env::temp_dir().join("openpickle-acp-oauth.sock")
    }

    /// Forwards a custom-scheme OAuth callback URL (`kakao...://oauth?...` or
    /// `com.pickle.client.auth://google?...`) from a browser-spawned `openpickle-acp oauth-callback`
    /// invocation to the waiting `openpickle-acp login` process.
    pub fn forward_callback(url: &str) -> io::Result<()> {
        forward_callback_to(&socket_path(), url)
    }

    pub fn forward_callback_to(path: &Path, url: &str) -> io::Result<()> {
        let mut stream = UnixStream::connect(path)?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(url.as_bytes())?;
        stream.write_all(b"\n")?;
        stream.flush()?;
        let _ = stream.shutdown(Shutdown::Write);
        let mut ack = [0u8; 1];
        let _ = stream.read(&mut ack);
        Ok(())
    }

    /// Temporarily registers `openpickle-acp kakao-callback %u` as the `xdg-mime` handler for
    /// Kakao's URL scheme and listens on a `0600` Unix domain socket until dropped.
    pub struct CallbackGuard {
        socket: PathBuf,
        listener: UnixListener,
        desktop_file: Option<PathBuf>,
        previous_handler: Option<String>,
        mime: String,
    }

    impl CallbackGuard {
        pub fn start(config: &KakaoConfig) -> io::Result<Self> {
            Self::start_for_scheme(kakao_scheme(config))
        }

        pub fn start_for_scheme(scheme: &str) -> io::Result<Self> {
            let socket = socket_path();
            let _ = fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket)?;
            fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;

            let mime = format!("x-scheme-handler/{scheme}");
            let previous_handler = query_xdg_mime(&mime);
            let desktop_file = install_temp_desktop_handler(&mime).ok();

            Ok(Self {
                socket,
                listener,
                desktop_file,
                previous_handler,
                mime,
            })
        }

        /// Non-blocking poll for one callback URL from the browser.
        pub fn try_recv(&self) -> Option<String> {
            let (mut stream, _) = self.listener.accept().ok()?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut line = String::new();
            let _ = BufReader::new(&stream)
                .take(MAX_CALLBACK_BYTES)
                .read_line(&mut line);
            let _ = stream.write_all(b"1");
            let _ = stream.flush();
            let trimmed = line.trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        }
    }

    impl Drop for CallbackGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.socket);
            if let Some(prev) = &self.previous_handler
                && !prev.is_empty()
                && prev != DESKTOP_NAME
            {
                let _ = Command::new("xdg-mime")
                    .args(["default", prev, &self.mime])
                    .status();
            }
            if let Some(desktop) = &self.desktop_file {
                let _ = fs::remove_file(desktop);
            }
        }
    }

    fn query_xdg_mime(mime: &str) -> Option<String> {
        let out = Command::new("xdg-mime")
            .args(["query", "default", mime])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let val = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!val.is_empty()).then_some(val)
    }

    fn install_temp_desktop_handler(mime: &str) -> io::Result<PathBuf> {
        let exe = std::env::current_exe()?;
        let data_home = dirs::data_dir()
            .ok_or_else(|| io::Error::other("could not locate XDG data directory"))?;
        let apps = data_home.join("applications");
        fs::create_dir_all(&apps)?;
        let path = apps.join(DESKTOP_NAME);
        let exe_escaped = exe
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
            .replace('`', "\\`")
            .replace('%', "%%");
        let content = format!(
            "[Desktop Entry]\nType=Application\nName=OpenPickle OAuth Sign-In\nNoDisplay=true\nExec=\"{exe_escaped}\" oauth-callback %u\nMimeType={mime};\n"
        );
        fs::write(&path, content)?;
        let _ = Command::new("xdg-mime")
            .args(["default", DESKTOP_NAME, mime])
            .status();
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_trailing_slash_callback_urls() {
        let config = KakaoConfig::default();
        let with_slash = format!("{KAKAO_REDIRECT_URI}/?code=abc123");
        let normalized = normalize_callback_input(&with_slash, &config);
        assert_eq!(normalized, format!("{KAKAO_REDIRECT_URI}?code=abc123"));
        assert_eq!(config.parse_code(&normalized).unwrap(), "abc123");
    }
}
