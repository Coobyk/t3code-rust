//! Named server secrets: one `<name>.bin` file per secret in a 0700 directory.
//!
//! `create` is the atomic "first writer wins" primitive (hard link from a private temp file);
//! replay markers and one-time state rely on it failing when the name already exists.

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::encoding::{random_bytes, random_uuid};

#[derive(Debug, thiserror::Error)]
pub enum SecretStoreError {
    #[error("Failed to secure {resource}.")]
    Secure {
        resource: String,
        #[source]
        cause: std::io::Error,
    },
    #[error("Refused {resource}: a secret name cannot contain a path separator.")]
    Name { resource: String },
    #[error("Failed to read {resource}.")]
    Read {
        resource: String,
        #[source]
        cause: std::io::Error,
    },
    #[error("Failed to persist {resource}.")]
    Persist {
        resource: String,
        #[source]
        cause: std::io::Error,
    },
    #[error("Failed to read {resource} after concurrent creation.")]
    ConcurrentRead { resource: String },
    #[error("Failed to remove {resource}.")]
    Remove {
        resource: String,
        #[source]
        cause: std::io::Error,
    },
    #[error("Failed to decode {resource}.")]
    Decode { resource: String, message: String },
    #[error("Failed to encode {resource}.")]
    Encode { resource: String, message: String },
}

impl SecretStoreError {
    /// True when a `create` lost to an existing secret of the same name.
    pub fn is_already_exists(&self) -> bool {
        matches!(self, Self::Persist { cause, .. } if cause.kind() == ErrorKind::AlreadyExists)
    }
}

#[async_trait]
pub trait SecretStore: Send + Sync + 'static {
    /// Directory holding the secrets, when they live on disk.
    fn directory(&self) -> Option<&Path> {
        None
    }
    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretStoreError>;
    /// Writes or replaces the secret.
    async fn set(&self, name: &str, value: &[u8]) -> Result<(), SecretStoreError>;
    /// Writes the secret only when the name is free; otherwise fails with an already-exists error.
    async fn create(&self, name: &str, value: &[u8]) -> Result<(), SecretStoreError>;
    async fn remove(&self, name: &str) -> Result<(), SecretStoreError>;

    /// Returns the secret, creating `bytes` random bytes on first use. An empty file left by an
    /// interrupted write is treated as missing and repaired.
    async fn get_or_create_random(
        &self,
        name: &str,
        bytes: usize,
    ) -> Result<Vec<u8>, SecretStoreError> {
        match self.get(name).await? {
            Some(existing) if !existing.is_empty() => return Ok(existing),
            Some(_) => self.remove(name).await?,
            None => {}
        }
        let generated = random_bytes(bytes);
        match self.create(name, &generated).await {
            Ok(()) => Ok(generated),
            Err(error) if error.is_already_exists() => match self.get(name).await? {
                Some(existing) => Ok(existing),
                None => Err(SecretStoreError::ConcurrentRead {
                    resource: format!("secret {name}"),
                }),
            },
            Err(error) => Err(error),
        }
    }
}

fn validate_name(name: &str) -> Result<(), SecretStoreError> {
    if name.contains(['/', '\\', '\0']) {
        return Err(SecretStoreError::Name {
            resource: format!("secret {name:?}"),
        });
    }
    Ok(())
}

/// File-backed store. File I/O runs on the blocking pool.
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    directory: PathBuf,
}

impl FileSecretStore {
    pub fn open(directory: impl Into<PathBuf>) -> Result<Self, SecretStoreError> {
        let directory = directory.into();
        let secure = |cause| SecretStoreError::Secure {
            resource: format!("secrets directory {}", directory.display()),
            cause,
        };
        std::fs::create_dir_all(&directory).map_err(secure)?;
        set_mode(&directory, 0o700).map_err(secure)?;
        Ok(Self { directory })
    }

    fn path(&self, name: &str) -> Result<PathBuf, SecretStoreError> {
        validate_name(name)?;
        Ok(self.directory.join(format!("{name}.bin")))
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

fn temp_path(secret_path: &Path) -> PathBuf {
    let mut name = secret_path.as_os_str().to_owned();
    name.push(format!(".{}.tmp", random_uuid()));
    PathBuf::from(name)
}

fn write_private(path: &Path, value: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(value)?;
    file.sync_all()?;
    set_mode(path, 0o600)
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(task)
        .await
        .unwrap_or_else(|error| Err(std::io::Error::other(error)))
}

#[async_trait]
impl SecretStore for FileSecretStore {
    fn directory(&self) -> Option<&Path> {
        Some(&self.directory)
    }

    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        let path = self.path(name)?;
        match blocking(move || std::fs::read(path)).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(cause) if cause.kind() == ErrorKind::NotFound => Ok(None),
            Err(cause) => Err(SecretStoreError::Read {
                resource: format!("secret {name}"),
                cause,
            }),
        }
    }

    async fn set(&self, name: &str, value: &[u8]) -> Result<(), SecretStoreError> {
        let path = self.path(name)?;
        let value = value.to_vec();
        blocking(move || {
            let temp = temp_path(&path);
            let result = write_private(&temp, &value)
                .and_then(|()| std::fs::rename(&temp, &path))
                .and_then(|()| set_mode(&path, 0o600));
            if result.is_err() {
                let _ = std::fs::remove_file(&temp);
            }
            result
        })
        .await
        .map_err(|cause| SecretStoreError::Persist {
            resource: format!("secret {name}"),
            cause,
        })
    }

    async fn create(&self, name: &str, value: &[u8]) -> Result<(), SecretStoreError> {
        let path = self.path(name)?;
        let value = value.to_vec();
        blocking(move || {
            let temp = temp_path(&path);
            // A hard link fails when the target exists, so exactly one creator wins and the
            // secret never appears half written.
            let result =
                write_private(&temp, &value).and_then(|()| std::fs::hard_link(&temp, &path));
            let _ = std::fs::remove_file(&temp);
            result
        })
        .await
        .map_err(|cause| SecretStoreError::Persist {
            resource: format!("secret {name}"),
            cause,
        })
    }

    async fn remove(&self, name: &str) -> Result<(), SecretStoreError> {
        let path = self.path(name)?;
        match blocking(move || std::fs::remove_file(path)).await {
            Ok(()) => Ok(()),
            Err(cause) if cause.kind() == ErrorKind::NotFound => Ok(()),
            Err(cause) => Err(SecretStoreError::Remove {
                resource: format!("secret {name}"),
                cause,
            }),
        }
    }
}

/// In-memory store with the same create/replace semantics, for tests and ephemeral hosts.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    secrets: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.secrets.lock().unwrap().keys().cloned().collect();
        names.sort();
        names
    }
}

#[async_trait]
impl SecretStore for MemorySecretStore {
    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        validate_name(name)?;
        Ok(self.secrets.lock().unwrap().get(name).cloned())
    }

    async fn set(&self, name: &str, value: &[u8]) -> Result<(), SecretStoreError> {
        validate_name(name)?;
        self.secrets
            .lock()
            .unwrap()
            .insert(name.to_owned(), value.to_vec());
        Ok(())
    }

    async fn create(&self, name: &str, value: &[u8]) -> Result<(), SecretStoreError> {
        validate_name(name)?;
        let mut secrets = self.secrets.lock().unwrap();
        if secrets.contains_key(name) {
            return Err(SecretStoreError::Persist {
                resource: format!("secret {name}"),
                cause: std::io::Error::from(ErrorKind::AlreadyExists),
            });
        }
        secrets.insert(name.to_owned(), value.to_vec());
        Ok(())
    }

    async fn remove(&self, name: &str) -> Result<(), SecretStoreError> {
        validate_name(name)?;
        self.secrets.lock().unwrap().remove(name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_store_round_trips_and_create_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::open(dir.path().join("secrets")).unwrap();
        assert_eq!(store.get("missing").await.unwrap(), None);
        store.set("a", b"one").await.unwrap();
        store.set("a", b"two").await.unwrap();
        assert_eq!(store.get("a").await.unwrap().as_deref(), Some(&b"two"[..]));
        store.create("b", b"first").await.unwrap();
        let error = store.create("b", b"second").await.unwrap_err();
        assert!(error.is_already_exists());
        assert_eq!(
            store.get("b").await.unwrap().as_deref(),
            Some(&b"first"[..])
        );
        store.remove("b").await.unwrap();
        store.remove("b").await.unwrap();
        // No temp files are left behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("secrets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(leftovers, vec!["a.bin".to_owned()]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_store_uses_private_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("secrets");
        let store = FileSecretStore::open(&root).unwrap();
        store.set("k", b"v").await.unwrap();
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(root.join("k.bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn names_with_separators_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::open(dir.path()).unwrap();
        for name in ["../x", "a/b", "a\\b", "a\0b"] {
            assert!(matches!(
                store.get(name).await,
                Err(SecretStoreError::Name { .. })
            ));
            assert!(matches!(
                store.set(name, b"x").await,
                Err(SecretStoreError::Name { .. })
            ));
        }
    }

    #[tokio::test]
    async fn get_or_create_random_is_stable_and_repairs_empty_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::open(dir.path()).unwrap();
        let first = store.get_or_create_random("key", 32).await.unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(store.get_or_create_random("key", 32).await.unwrap(), first);
        std::fs::write(dir.path().join("empty.bin"), b"").unwrap();
        let repaired = store.get_or_create_random("empty", 16).await.unwrap();
        assert_eq!(repaired.len(), 16);
        assert_eq!(store.get("empty").await.unwrap().unwrap(), repaired);
    }
}
