//! Credential storage port and a file-backed implementation.
//!
//! Security policy (issues #27 and #29):
//! - Secrets that do not belong in a general-purpose database (Remote API bearer tokens and the
//!   optional TMDB token) are stored here instead of in the SQLite `settings` table.
//! - [`FileSecretStore`] persists a small JSON map in a file created with owner-only permissions
//!   (`0600` on Unix). This is the documented, cross-platform fallback for systems without an OS
//!   credential manager; [`CredentialStore`] is a port so an OS keychain/Keychain/Credential
//!   Manager implementation can be substituted without touching callers.
//! - Values are never logged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Port for reading and writing small string secrets outside of general-purpose storage.
///
/// Implementations must persist values so they survive restarts and must never log secret values.
pub trait CredentialStore: Send + Sync {
    /// Returns the stored secret for `key`, or `None` if it is absent or empty.
    ///
    /// # Errors
    ///
    /// Returns an error string if the backing store cannot be read.
    fn get(&self, key: &str) -> Result<Option<String>, String>;

    /// Stores `value` for `key`. An empty `value` removes the entry.
    ///
    /// # Errors
    ///
    /// Returns an error string if the backing store cannot be written.
    fn set(&self, key: &str, value: &str) -> Result<(), String>;

    /// Removes `key` if present. Missing keys are not an error.
    ///
    /// # Errors
    ///
    /// Returns an error string if the backing store cannot be written.
    fn remove(&self, key: &str) -> Result<(), String>;
}

/// JSON-file [`CredentialStore`] that writes with owner-only file permissions.
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    path: PathBuf,
}

impl FileSecretStore {
    /// Creates a store backed by the file at `path` (created on first write).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Returns the backing file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_map(&self) -> Result<BTreeMap<String, String>, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(BTreeMap::new());
                }
                serde_json::from_str(&raw)
                    .map_err(|err| format!("failed to parse credential store: {err}"))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(err) => Err(format!("failed to read credential store: {err}")),
        }
    }

    fn write_map(&self, map: &BTreeMap<String, String>) -> Result<(), String> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create credential directory: {err}"))?;
        }
        let encoded = serde_json::to_vec_pretty(map)
            .map_err(|err| format!("failed to encode credential store: {err}"))?;
        write_restricted(&self.path, &encoded)
    }
}

impl CredentialStore for FileSecretStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self
            .read_map()?
            .get(key)
            .cloned()
            .filter(|value| !value.is_empty()))
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let mut map = self.read_map()?;
        if value.is_empty() {
            map.remove(key);
        } else {
            map.insert(key.to_owned(), value.to_owned());
        }
        self.write_map(&map)
    }

    fn remove(&self, key: &str) -> Result<(), String> {
        let mut map = self.read_map()?;
        if map.remove(key).is_some() {
            self.write_map(&map)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn write_restricted(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| format!("failed to open credential store: {err}"))?;
    file.write_all(data)
        .map_err(|err| format!("failed to write credential store: {err}"))?;
    file.sync_all()
        .map_err(|err| format!("failed to flush credential store: {err}"))?;
    // `create` honors `mode` only for new files; enforce it for pre-existing files too.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("failed to restrict credential store permissions: {err}"))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_restricted(path: &Path, data: &[u8]) -> Result<(), String> {
    std::fs::write(path, data).map_err(|err| format!("failed to write credential store: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("rustorrent-secrets-{name}-{nanos}.json"))
    }

    #[test]
    fn round_trips_values_and_removes_empty() {
        let path = temp_path("roundtrip");
        let store = FileSecretStore::new(&path);
        assert_eq!(store.get("a").expect("get"), None);

        store.set("a", "secret-value").expect("set");
        assert_eq!(
            store.get("a").expect("get"),
            Some(String::from("secret-value"))
        );

        store.set("a", "").expect("clear");
        assert_eq!(store.get("a").expect("get"), None);

        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn writes_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_path("perms");
        let store = FileSecretStore::new(&path);
        store.set("token", "value").expect("set");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_file_reads_as_empty() {
        let path = temp_path("missing");
        let store = FileSecretStore::new(&path);
        assert_eq!(store.get("nope").expect("get"), None);
        store.remove("nope").expect("remove no-op");
    }
}
