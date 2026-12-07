//! File-locked, atomic credential storage for `openpickle-acp`.
//!
//! Stored separately from `openpickle-desktop`'s `session.json` so both the desktop app and ACP
//! sessions (T3 Code, Zed, etc.) keep independent single-use refresh chains without contention.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use openpickle_api::{LoginSessionRefresh, SessionLockGuard, SessionSnapshot};
use serde::{Deserialize, Serialize};

/// Persisted ACP login session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpSession {
    pub login_session_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

impl fmt::Debug for AcpSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpSession")
            .field("device_id", &self.device_id)
            .field("user_id", &self.user_id)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    /// Opens the default store under `OPENPICKLE_ACP_DATA_DIR`, or `$XDG_DATA_HOME/openpickle`
    /// (falling back to platform `dirs::data_dir()/openpickle`).
    pub fn open_default() -> io::Result<Self> {
        if let Ok(explicit) = std::env::var("OPENPICKLE_ACP_DATA_DIR")
            && !explicit.trim().is_empty()
        {
            return Self::at(PathBuf::from(explicit.trim()));
        }
        let base = dirs::data_dir()
            .ok_or_else(|| io::Error::other("could not locate user data directory"))?;
        Self::at(base.join("openpickle"))
    }

    pub fn at(root: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn session_path(&self) -> PathBuf {
        self.root.join("acp-session.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join("acp-session.lock")
    }

    /// Acquires an exclusive process lock around token read/modify/write operations.
    pub fn with_lock<T>(&self, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let lock_file = self.acquire_lock_file()?;
        let result = f();
        let _ = lock_file.unlock();
        result
    }

    fn acquire_lock_file(&self) -> io::Result<File> {
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.lock_path(), fs::Permissions::from_mode(0o600));
        }
        lock_file.lock()?;
        Ok(lock_file)
    }

    /// Acquires the exclusive lock for an entire refresh-and-persist cycle so concurrent
    /// `openpickle-acp` processes never double-spend the same single-use `ls_…` refresh token.
    pub fn lock_for_refresh(
        &self,
        fallback_device_id: String,
        fallback_base_url: Option<String>,
    ) -> io::Result<Box<dyn SessionLockGuard>> {
        let lock_file = self.acquire_lock_file()?;
        Ok(Box::new(LockedSessionStore {
            store: self.clone(),
            lock_file,
            fallback_device_id,
            fallback_base_url,
        }))
    }

    pub fn load(&self) -> io::Result<Option<AcpSession>> {
        let bytes = match fs::read(self.session_path()) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let session: AcpSession = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid ACP session file"))?;
        if session.login_session_token.trim().is_empty() || session.device_id.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete ACP session file",
            ));
        }
        Ok(Some(session))
    }

    pub fn save(&self, session: &AcpSession) -> io::Result<()> {
        self.with_lock(|| {
            let bytes = serde_json::to_vec_pretty(session)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            write_private_atomically(&self.session_path(), &bytes)
        })
    }

    /// Updates only the rotated refresh token / JWT inside the lock, preserving device_id/base_url.
    pub fn save_rotation(
        &self,
        next_token: &str,
        next_jwt: &str,
        expires_at: &str,
        fallback_device_id: &str,
        fallback_base_url: Option<&str>,
    ) -> io::Result<()> {
        self.with_lock(|| {
            self.save_rotation_unlocked(
                next_token,
                next_jwt,
                expires_at,
                fallback_device_id,
                fallback_base_url,
            )
        })
    }

    fn save_rotation_unlocked(
        &self,
        next_token: &str,
        next_jwt: &str,
        expires_at: &str,
        fallback_device_id: &str,
        fallback_base_url: Option<&str>,
    ) -> io::Result<()> {
        let mut current = self.load().ok().flatten().unwrap_or(AcpSession {
            login_session_token: String::new(),
            access_token: None,
            expires_at: None,
            user_id: None,
            device_id: fallback_device_id.to_owned(),
            base_url: fallback_base_url.map(str::to_owned),
        });
        current.login_session_token = next_token.to_owned();
        current.access_token = Some(next_jwt.to_owned());
        current.expires_at = Some(expires_at.to_owned());
        let bytes = serde_json::to_vec_pretty(&current)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        write_private_atomically(&self.session_path(), &bytes)
    }

    pub fn clear(&self) -> io::Result<()> {
        self.with_lock(|| {
            let path = self.session_path();
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        })
    }
}

struct LockedSessionStore {
    store: SessionStore,
    lock_file: File,
    fallback_device_id: String,
    fallback_base_url: Option<String>,
}

impl SessionLockGuard for LockedSessionStore {
    fn reload(&self) -> io::Result<Option<SessionSnapshot>> {
        Ok(self.store.load()?.map(|s| SessionSnapshot {
            refresh_token: s.login_session_token,
            access_token: s.access_token,
        }))
    }

    fn save_rotation(&self, refresh: &LoginSessionRefresh) -> io::Result<()> {
        self.store.save_rotation_unlocked(
            &refresh.login_session_token,
            &refresh.login_session_jwt,
            &refresh.expires_at,
            &self.fallback_device_id,
            self.fallback_base_url.as_deref(),
        )
    }
}

impl Drop for LockedSessionStore {
    fn drop(&mut self) {
        let _ = self.lock_file.unlock();
    }
}

fn write_private_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = create_private_file(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_and_rotates_session_atomically() {
        let dir =
            std::env::temp_dir().join(format!("openpickle-acp-store-{}", uuid::Uuid::new_v4()));
        let store = SessionStore::at(dir.clone()).unwrap();
        assert!(store.load().unwrap().is_none());

        let initial = AcpSession {
            login_session_token: "ls_first".into(),
            access_token: None,
            expires_at: None,
            user_id: Some("user-1".into()),
            device_id: "DEV-1".into(),
            base_url: None,
        };
        store.save(&initial).unwrap();
        assert_eq!(store.load().unwrap(), Some(initial));

        store
            .save_rotation("ls_second", "jwt_2", "2026-12-13T00:00:00Z", "DEV-1", None)
            .unwrap();
        let rotated = store.load().unwrap().unwrap();
        assert_eq!(rotated.login_session_token, "ls_second");
        assert_eq!(rotated.access_token.as_deref(), Some("jwt_2"));
        assert_eq!(rotated.user_id.as_deref(), Some("user-1"));

        store.clear().unwrap();
        assert!(store.load().unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }
}
