//! Registration helper for T3 Code (`~/.t3/userdata/settings.json`).
//!
//! Aligns with Omarchy's `omarchy-install-ai-t3-code` (`T3CODE_HOME`) and T3 Code's local
//! `acpRegistry` provider schema.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::{Map, Value, json};

pub const DEFAULT_PROVIDER_ID: &str = "pickle-acp";
pub const DEFAULT_DISPLAY_NAME: &str = "Pickle (피클)";

#[derive(Clone, Debug)]
pub struct RegistrationResult {
    pub settings_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub provider_id: String,
    pub command_path: PathBuf,
    pub changed: bool,
}

/// Resolves T3 Code's `settings.json`:
/// 1. `T3_SETTINGS_PATH`
/// 2. `$T3CODE_HOME/userdata/settings.json`
/// 3. `$HOME/.t3/userdata/settings.json`
pub fn default_t3_settings_path() -> io::Result<PathBuf> {
    if let Ok(explicit) = std::env::var("T3_SETTINGS_PATH")
        && !explicit.trim().is_empty()
    {
        return Ok(PathBuf::from(explicit.trim()));
    }
    let home = if let Ok(t3_home) = std::env::var("T3CODE_HOME")
        && !t3_home.trim().is_empty()
    {
        PathBuf::from(t3_home.trim())
    } else {
        dirs::home_dir()
            .ok_or_else(|| io::Error::other("could not determine home directory"))?
            .join(".t3")
    };
    Ok(home.join("userdata").join("settings.json"))
}

pub fn register_in_t3_settings(
    settings_path: &Path,
    command_path: &Path,
    unregister: bool,
    dry_run: bool,
) -> io::Result<RegistrationResult> {
    let raw = fs::read_to_string(settings_path)?;
    let mut root: Value = serde_json::from_str(&raw).map_err(|err| {
        io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {err}"))
    })?;
    let obj = root.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "settings root must be an object",
        )
    })?;

    let providers = obj
        .entry("providerInstances")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "providerInstances must be a JSON object",
            )
        })?;

    let changed = if unregister {
        providers.remove(DEFAULT_PROVIDER_ID).is_some()
    } else {
        let existing = providers
            .get(DEFAULT_PROVIDER_ID)
            .and_then(Value::as_object);
        let enabled = existing
            .and_then(|e| e.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let usage_access = existing
            .and_then(|e| e.get("usageAccess"))
            .and_then(Value::as_str)
            .unwrap_or("allowed")
            .to_owned();
        let mut config = existing
            .and_then(|e| e.get("config"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        config.insert("source".into(), json!("local"));
        config.insert(
            "commandPath".into(),
            json!(command_path.to_string_lossy().into_owned()),
        );
        config.insert("commandArgs".into(), json!([]));

        let mut entry = existing.cloned().unwrap_or_default();
        entry.insert("driver".into(), json!("acpRegistry"));
        entry.insert("displayName".into(), json!(DEFAULT_DISPLAY_NAME));
        entry.insert("enabled".into(), json!(enabled));
        entry.insert("usageAccess".into(), json!(usage_access));
        entry.insert("config".into(), Value::Object(config));
        let unchanged = existing == Some(&entry);
        if !unchanged {
            providers.insert(DEFAULT_PROVIDER_ID.into(), Value::Object(entry));
        }
        !unchanged
    };

    let mut backup_path = None;
    if changed && !dry_run {
        let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
        let backup = settings_path.with_file_name(format!(
            "{}.bak-openpickle-acp-{stamp}",
            settings_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("settings.json")
        ));
        fs::copy(settings_path, &backup)?;
        let serialized = serde_json::to_string_pretty(&root)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let tmp = settings_path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        fs::write(&tmp, format!("{serialized}\n"))?;
        fs::rename(&tmp, settings_path)?;
        backup_path = Some(backup);
    }

    Ok(RegistrationResult {
        settings_path: settings_path.to_path_buf(),
        backup_path,
        provider_id: DEFAULT_PROVIDER_ID.to_owned(),
        command_path: command_path.to_path_buf(),
        changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_backs_up_and_unregisters_provider_cleanly() {
        let dir = std::env::temp_dir().join(format!("openpickle-acp-t3-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        fs::write(
            &settings,
            r#"{"theme":"omarchy","providerInstances":{"existing":{"driver":"codex"}}}"#,
        )
        .unwrap();

        let bin = PathBuf::from("/usr/bin/openpickle-acp");
        let res = register_in_t3_settings(&settings, &bin, false, false).unwrap();
        assert!(res.changed);
        assert!(res.backup_path.as_ref().unwrap().exists());

        let updated: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(updated["theme"], "omarchy");
        assert_eq!(updated["providerInstances"]["existing"]["driver"], "codex");
        assert_eq!(
            updated["providerInstances"]["pickle-acp"]["driver"],
            "acpRegistry"
        );
        assert_eq!(
            updated["providerInstances"]["pickle-acp"]["config"]["commandPath"],
            "/usr/bin/openpickle-acp"
        );

        let removed = register_in_t3_settings(&settings, &bin, true, false).unwrap();
        assert!(removed.changed);
        let after: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert!(after["providerInstances"].get("pickle-acp").is_none());

        let _ = fs::remove_dir_all(dir);
    }
}
