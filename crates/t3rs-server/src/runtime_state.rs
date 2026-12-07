//! The runtime record a running server leaves on disk for local clients.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// The managed policy a server loaded at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedManagedPolicy {
    pub source: String,
    pub organization: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedServerRuntimeState {
    pub version: RuntimeStateVersion,
    pub pid: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_network_only: Option<bool>,
    pub port: i64,
    pub origin: String,
    /// Dev is single-origin: browsers must pair through this URL, not `origin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_url: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_managed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// `Some(None)` is "no policy"; absent from older servers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub managed_policy: Option<Option<PersistedManagedPolicy>>,
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The literal `1`; any other version fails to decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeStateVersion;

impl Serialize for RuntimeStateVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(1)
    }
}

impl<'de> Deserialize<'de> for RuntimeStateVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Number(number) if number.as_f64() == Some(1.0) => Ok(Self),
            other => Err(serde::de::Error::custom(format!(
                "expected runtime state version 1, got {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeStateOperation {
    Persist,
    Read,
    Decode,
    Clear,
}

impl RuntimeStateOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Persist => "persist",
            Self::Read => "read",
            Self::Decode => "decode",
            Self::Clear => "clear",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Failed to {} server runtime state at {}.", .operation.as_str(), .state_path.display())]
pub struct ServerRuntimeStateError {
    pub operation: RuntimeStateOperation,
    pub state_path: PathBuf,
    #[source]
    pub cause: Box<dyn std::error::Error + Send + Sync>,
}

impl ServerRuntimeStateError {
    fn new(
        operation: RuntimeStateOperation,
        path: &Path,
        cause: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            operation,
            state_path: path.to_owned(),
            cause: cause.into(),
        }
    }

    pub(crate) fn warn(&self) {
        tracing::warn!(
            operation = self.operation.as_str(),
            state_path = %self.state_path.display(),
            cause = %self.cause,
            "{self}"
        );
    }
}

pub fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]")
}

pub fn format_host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// The origin local clients reach: the bind host, or loopback for an unset or wildcard host.
pub fn runtime_origin(host: Option<&str>, port: u16) -> String {
    let hostname = match host {
        Some(host) if !host.is_empty() && !is_wildcard_host(host) => format_host_for_url(host),
        _ => "127.0.0.1".to_owned(),
    };
    format!("http://{hostname}:{port}")
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeStateInput {
    pub host: Option<String>,
    pub private_network_only: bool,
    pub dev_url: Option<String>,
    pub port: u16,
    pub service_managed: bool,
    pub server_version: String,
    pub managed_policy: Option<Option<PersistedManagedPolicy>>,
}

pub fn make_persisted_server_runtime_state(
    input: RuntimeStateInput,
    now: chrono::DateTime<chrono::Utc>,
) -> PersistedServerRuntimeState {
    let host = input.host.filter(|host| !host.is_empty());
    PersistedServerRuntimeState {
        version: RuntimeStateVersion,
        pid: i64::from(std::process::id()),
        owner_id: None,
        origin: runtime_origin(host.as_deref(), input.port),
        host,
        private_network_only: input.private_network_only.then_some(true),
        port: i64::from(input.port),
        dev_url: input.dev_url.filter(|url| !url.is_empty()),
        started_at: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        service_managed: input.service_managed.then_some(true),
        server_version: Some(input.server_version),
        managed_policy: input.managed_policy,
    }
}

/// Writes through a temporary sibling and renames, so readers never see a partial record.
fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    // Resolve a symlinked record so the write preserves the link.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let directory = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_owned);
    std::fs::create_dir_all(&directory)?;
    let file_name = target.file_name().unwrap_or_default().to_string_lossy();
    let temp = directory.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

pub async fn persist_server_runtime_state(
    path: &Path,
    state: &PersistedServerRuntimeState,
) -> Result<(), ServerRuntimeStateError> {
    let contents = serde_json::to_string(state)
        .map(|json| format!("{json}\n"))
        .map_err(|cause| {
            ServerRuntimeStateError::new(RuntimeStateOperation::Persist, path, cause)
        })?;
    let owned = path.to_owned();
    tokio::task::spawn_blocking(move || write_atomically(&owned, &contents))
        .await
        .map_err(|cause| ServerRuntimeStateError::new(RuntimeStateOperation::Persist, path, cause))?
        .map_err(|cause| ServerRuntimeStateError::new(RuntimeStateOperation::Persist, path, cause))
}

/// Removes the record. A missing record is fine; other failures are logged, never raised.
pub async fn clear_persisted_server_runtime_state(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            ServerRuntimeStateError::new(RuntimeStateOperation::Clear, path, error).warn();
        }
    }
}

/// Probes existence only; a process we may not signal is still alive.
pub fn is_process_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 performs error checking only and delivers nothing.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        // No portable probe here; our own pid is the only one known alive.
        pid == i64::from(std::process::id())
    }
}

fn decode_state(
    path: &Path,
    raw: &str,
) -> Result<Option<PersistedServerRuntimeState>, ServerRuntimeStateError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(trimmed)
        .map(Some)
        .map_err(|cause| ServerRuntimeStateError::new(RuntimeStateOperation::Decode, path, cause))
}

/// The record, or `None` when it is missing, empty, unreadable or malformed (logged).
pub async fn read_persisted_server_runtime_state(
    path: &Path,
) -> Option<PersistedServerRuntimeState> {
    let result = match tokio::fs::read_to_string(path).await {
        Ok(raw) => decode_state(path, &raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ServerRuntimeStateError::new(
            RuntimeStateOperation::Read,
            path,
            error,
        )),
    };
    result.unwrap_or_else(|error| {
        error.warn();
        None
    })
}

/// The runtime record, only while its server process is alive. Read this
/// before sending credentials to the recorded origin: a killed server leaves
/// its record behind, and another process may own its port by now.
pub async fn read_live_server_runtime_state(path: &Path) -> Option<PersistedServerRuntimeState> {
    read_persisted_server_runtime_state(path)
        .await
        .filter(|state| is_process_alive(state.pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> RuntimeStateInput {
        RuntimeStateInput {
            port: 3773,
            server_version: "1.2.3".into(),
            ..Default::default()
        }
    }

    #[test]
    fn origin_uses_loopback_for_unset_and_wildcard_hosts() {
        assert_eq!(runtime_origin(None, 80), "http://127.0.0.1:80");
        assert_eq!(runtime_origin(Some("0.0.0.0"), 80), "http://127.0.0.1:80");
        assert_eq!(runtime_origin(Some("::"), 80), "http://127.0.0.1:80");
        assert_eq!(runtime_origin(Some("[::]"), 80), "http://127.0.0.1:80");
        assert_eq!(runtime_origin(Some("::1"), 80), "http://[::1]:80");
        assert_eq!(runtime_origin(Some("10.0.0.5"), 80), "http://10.0.0.5:80");
    }

    #[test]
    fn optional_fields_are_omitted_unless_set() {
        let state = make_persisted_server_runtime_state(input(), chrono::DateTime::UNIX_EPOCH);
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "version": 1,
                "pid": std::process::id(),
                "port": 3773,
                "origin": "http://127.0.0.1:3773",
                "startedAt": "1970-01-01T00:00:00.000Z",
                "serverVersion": "1.2.3",
            })
        );
        let full = make_persisted_server_runtime_state(
            RuntimeStateInput {
                host: Some("0.0.0.0".into()),
                private_network_only: true,
                dev_url: Some("http://localhost:5173/".into()),
                service_managed: true,
                managed_policy: Some(None),
                ..input()
            },
            chrono::DateTime::UNIX_EPOCH,
        );
        let json = serde_json::to_value(&full).unwrap();
        assert_eq!(json["host"], "0.0.0.0");
        assert_eq!(json["privateNetworkOnly"], true);
        assert_eq!(json["devUrl"], "http://localhost:5173/");
        assert_eq!(json["serviceManaged"], true);
        assert!(json["managedPolicy"].is_null());
        assert!(json.as_object().unwrap().contains_key("managedPolicy"));
        let round: PersistedServerRuntimeState = serde_json::from_value(json).unwrap();
        assert_eq!(round, full);
    }

    #[tokio::test]
    async fn persists_reads_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/server-runtime.json");
        assert!(read_persisted_server_runtime_state(&path).await.is_none());
        let state = make_persisted_server_runtime_state(input(), chrono::Utc::now());
        persist_server_runtime_state(&path, &state).await.unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("}\n"));
        assert_eq!(
            read_persisted_server_runtime_state(&path).await,
            Some(state.clone())
        );
        assert_eq!(read_live_server_runtime_state(&path).await, Some(state));
        // No temporary files are left behind.
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        clear_persisted_server_runtime_state(&path).await;
        clear_persisted_server_runtime_state(&path).await;
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn empty_malformed_and_foreign_versions_read_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        for contents in [
            "",
            "  \n",
            "{not json",
            r#"{"version":2,"pid":1,"port":1,"origin":"x","startedAt":"y"}"#,
        ] {
            std::fs::write(&path, contents).unwrap();
            assert!(
                read_persisted_server_runtime_state(&path).await.is_none(),
                "{contents}"
            );
        }
    }

    #[tokio::test]
    async fn dead_owner_is_not_live() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut state = make_persisted_server_runtime_state(input(), chrono::Utc::now());
        // A reaped child's pid no longer names a live process.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        state.pid = i64::from(child.id());
        child.wait().unwrap();
        persist_server_runtime_state(&path, &state).await.unwrap();
        assert!(read_persisted_server_runtime_state(&path).await.is_some());
        #[cfg(unix)]
        assert!(read_live_server_runtime_state(&path).await.is_none());
    }

    #[test]
    fn process_liveness_rejects_invalid_pids() {
        assert!(!is_process_alive(0));
        assert!(!is_process_alive(-1));
        assert!(is_process_alive(i64::from(std::process::id())));
    }
}
