//! Single-instance IPC (Kakao OAuth callback handoff + live Omarchy theme reload) and desktop
//! URL scheme registration on Linux.
//!
//! When the user clicks **Continue with Kakao**, the desktop app registers itself as the
//! `x-scheme-handler/kakao41aae57a320049f89503212f8452b399` handler via `xdg-mime` and listens
//! on a private `0600` Unix domain socket (`$XDG_RUNTIME_DIR/openpickle-kakao.sock`). When the
//! browser redirects to `kakao...://oauth?code=...`, the OS spawns a short-lived `openpickle <url>`
//! process, which forwards the callback URL over the socket to the running instance and exits.
//! Omarchy's `theme-set` hook can also run `openpickle --reload-theme` to trigger an immediate
//! repaint over the same socket.

use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures::channel::mpsc::UnboundedSender;
use openpickle_api::kakao::KAKAO_REDIRECT_URI;

const SOCKET_NAME: &str = "openpickle-kakao.sock";
const DESKTOP_ID: &str = "openpickle.desktop";
const RELOAD_THEME_CMD: &str = "RELOAD_THEME";
const MAX_IPC_BYTES: usize = 4096;

/// Event delivered from a helper `openpickle` invocation to the running desktop instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpcEvent {
    KakaoCallback(String),
    ReloadTheme,
}

/// Returns `true` when `arg` looks like a Kakao OAuth callback URL for Pickle.
pub fn is_kakao_callback(arg: &str) -> bool {
    let trimmed = arg.trim();
    trimmed.starts_with(&format!("{KAKAO_REDIRECT_URI}?"))
        || trimmed.starts_with(&format!("{KAKAO_REDIRECT_URI}/?"))
}

/// Normalizes browser-canonicalized trailing slashes (`kakao...://oauth/?code=...`).
pub fn normalize_callback(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix(&format!("{KAKAO_REDIRECT_URI}/?")) {
        format!("{KAKAO_REDIRECT_URI}?{rest}")
    } else {
        trimmed.to_owned()
    }
}

/// Private per-user socket path under `$XDG_RUNTIME_DIR` (falling back to the app data folder).
pub fn socket_path() -> io::Result<PathBuf> {
    if let Some(runtime) = dirs::runtime_dir() {
        return Ok(runtime.join(SOCKET_NAME));
    }
    let data = dirs::data_dir()
        .ok_or_else(|| io::Error::other("no runtime or data directory for IPC socket"))?;
    let dir = data.join("openpickle");
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir.join(SOCKET_NAME))
}

fn send_ipc_line(path: &Path, line: &str) -> io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut ack = [0u8; 1];
    stream.read_exact(&mut ack)?;
    if ack[0] != b'K' {
        return Err(io::Error::other(
            "running OpenPickle rejected the IPC request",
        ));
    }
    Ok(())
}

/// Forwards a Kakao callback URL to the running OpenPickle instance.
pub fn forward_callback(raw_url: &str) -> io::Result<()> {
    let path = socket_path()?;
    forward_callback_to(&path, raw_url)
}

pub fn forward_callback_to(path: &Path, raw_url: &str) -> io::Result<()> {
    let normalized = normalize_callback(raw_url);
    if !is_kakao_callback(&normalized) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a Pickle Kakao OAuth callback URL",
        ));
    }
    send_ipc_line(path, &normalized)
}

/// Asks a running OpenPickle instance to reload the active Omarchy theme immediately.
pub fn notify_theme_reload() -> io::Result<()> {
    let path = socket_path()?;
    notify_theme_reload_to(&path)
}

pub fn notify_theme_reload_to(path: &Path) -> io::Result<()> {
    send_ipc_line(path, RELOAD_THEME_CMD)
}

/// Guard keeping the Linux single-instance IPC socket alive until the desktop app exits.
pub struct CallbackListener {
    path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Drop for CallbackListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Unblock the accept thread briefly if it is still waiting.
        let _ = UnixStream::connect(&self.path);
        fs::remove_file(&self.path).ok();
    }
}

/// Starts the single-instance Unix socket listener that routes IPC events into GPUI.
pub fn start_listener(tx: UnboundedSender<IpcEvent>) -> io::Result<CallbackListener> {
    let path = socket_path()?;
    start_listener_at(path, tx)
}

pub fn start_listener_at(
    path: PathBuf,
    tx: UnboundedSender<IpcEvent>,
) -> io::Result<CallbackListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::remove_file(&path).ok();
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    std::thread::Builder::new()
        .name("openpickle-ipc".into())
        .spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                let mut limited = BufReader::new(&stream).take(MAX_IPC_BYTES as u64);
                if limited.read_line(&mut line).is_err() {
                    continue;
                }
                let event = if line.trim() == RELOAD_THEME_CMD {
                    Some(IpcEvent::ReloadTheme)
                } else {
                    let normalized = normalize_callback(&line);
                    is_kakao_callback(&normalized).then_some(IpcEvent::KakaoCallback(normalized))
                };
                if let Some(event) = event
                    && tx.unbounded_send(event).is_ok()
                {
                    let _ = stream.write_all(b"K");
                    let _ = stream.flush();
                }
            }
        })?;

    Ok(CallbackListener { path, stop })
}

/// Ensures `x-scheme-handler/kakao...` points at OpenPickle on Linux desktops.
pub fn register_scheme() -> io::Result<()> {
    let scheme = KAKAO_REDIRECT_URI
        .split_once(':')
        .map(|(s, _)| s)
        .unwrap_or("kakao41aae57a320049f89503212f8452b399");
    let mime = format!("x-scheme-handler/{scheme}");

    let exe = std::env::current_exe()?;
    let system_desktop = Path::new("/usr/share/applications").join(DESKTOP_ID);
    let use_system = system_desktop.is_file() && exe == Path::new("/usr/bin/openpickle");

    if !use_system {
        let apps_dir = dirs::data_dir()
            .ok_or_else(|| io::Error::other("no XDG data directory"))?
            .join("applications");
        fs::create_dir_all(&apps_dir)?;
        let desktop_file = apps_dir.join(DESKTOP_ID);
        let exe_str = exe.display().to_string();
        let already_matches = fs::read_to_string(&desktop_file)
            .map(|existing| existing.contains(&exe_str) && existing.contains(&mime))
            .unwrap_or(false);
        if !already_matches {
            let exe_escaped = exe_str
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$")
                .replace('`', "\\`")
                .replace('%', "%%");
            let contents = format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=OpenPickle\n\
                 Comment=Native desktop app for Pickle\n\
                 Exec=\"{exe_escaped}\" %u\n\
                 Icon=openpickle\n\
                 Terminal=false\n\
                 Categories=Network;Chat;\n\
                 StartupWMClass=openpickle\n\
                 MimeType={mime};\n"
            );
            fs::write(&desktop_file, contents)?;
            let _ = Command::new("update-desktop-database")
                .arg(&apps_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    let status = Command::new("xdg-mime")
        .args(["default", DESKTOP_ID, &mime])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "xdg-mime exited with status {status}"
        )));
    }
    Ok(())
}

/// Opens `url` in the user's default Linux browser without blocking the UI thread.
pub fn open_browser(url: &str) -> io::Result<()> {
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_and_normalizes_trailing_slash_callbacks() {
        let plain = format!("{KAKAO_REDIRECT_URI}?code=abc123");
        let slashed = format!("{KAKAO_REDIRECT_URI}/?code=abc123");
        assert!(is_kakao_callback(&plain));
        assert!(is_kakao_callback(&slashed));
        assert!(!is_kakao_callback("https://example.com/?code=abc123"));
        assert_eq!(normalize_callback(&slashed), plain);
        assert_eq!(normalize_callback(&format!("  {plain}\n")), plain);
    }

    #[test]
    fn roundtrips_callback_and_theme_reload_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!("openpickle-sock-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kakao.sock");

        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let listener = start_listener_at(path.clone(), tx).expect("start listener");

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let sent = format!("{KAKAO_REDIRECT_URI}/?code=test-code-42");
        forward_callback_to(&path, &sent).expect("forward callback");
        assert_eq!(
            rx.try_recv().expect("received"),
            IpcEvent::KakaoCallback(format!("{KAKAO_REDIRECT_URI}?code=test-code-42"))
        );

        notify_theme_reload_to(&path).expect("notify theme reload");
        assert_eq!(rx.try_recv().expect("received"), IpcEvent::ReloadTheme);

        drop(listener);
        assert!(!path.exists());
        fs::remove_dir_all(dir).ok();
    }
}
