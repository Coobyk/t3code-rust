//! Server configuration, persisted settings and keybindings RPCs.
//!
//! Settings and keybindings are real files under `T3RS_HOME` (or `~/.t3rs`). The
//! configuration snapshot reflects this Rust server's actual capabilities; provider
//! discovery, managed policy and remote endpoint publication are composed in later
//! integration layers.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::stream;
use serde_json::{json, Map, Value};
use t3rs_contracts::{
    ClientServerSettingsPatch, KeybindingRule, ServerRemoveKeybindingInput,
    ServerUpsertKeybindingInput, SubscribeServerConfigRpcPayload,
};
use tokio::sync::broadcast;

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

fn home_dir() -> PathBuf {
    std::env::var_os("T3RS_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".t3rs")))
        .unwrap_or_else(|| PathBuf::from("/tmp/t3rs"))
}

fn read_json(path: &Path, fallback: Value) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(fallback)
}

fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(temporary, path)
}

fn merge_patch(current: &mut Value, patch: &Map<String, Value>) {
    if !current.is_object() {
        *current = json!({});
    }
    let target = current.as_object_mut().expect("object checked");
    for (key, value) in patch {
        match (target.get_mut(key), value) {
            (Some(existing), Value::Object(patch_object)) if existing.is_object() => {
                merge_patch(existing, patch_object);
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn parse_shortcut(chord: &str) -> Value {
    let mut key = String::new();
    let (mut meta, mut ctrl, mut shift, mut alt) = (false, false, false, false);
    for part in chord
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        match part.to_lowercase().as_str() {
            "meta" | "cmd" | "command" | "super" => meta = true,
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "alt" | "option" => alt = true,
            _ => key = part.to_string(),
        }
    }
    json!({
        "key": key,
        "metaKey": meta,
        "ctrlKey": ctrl,
        "shiftKey": shift,
        "altKey": alt,
        "modKey": meta || ctrl,
    })
}

fn resolved_keybindings(rules: &[KeybindingRule]) -> Vec<Value> {
    rules
        .iter()
        .map(|rule| {
            json!({
                "command": rule.command,
                "shortcut": parse_shortcut(&rule.key),
            })
        })
        .collect()
}

fn settings_error(settings_path: &Path, operation: &str, cause: impl serde::Serialize) -> RpcError {
    RpcError::fail(json!({
        "_tag": "ServerSettingsError",
        "settingsPath": settings_path,
        "operation": operation,
        "cause": serde_json::to_value(cause).unwrap_or_else(|_| json!("serialization failed")),
    }))
}

#[derive(Clone)]
pub struct ServerConfigManager {
    state: Arc<Mutex<ConfigState>>,
    events: broadcast::Sender<Value>,
    home: PathBuf,
}

struct ConfigState {
    settings: Value,
    keybindings: Vec<KeybindingRule>,
    version: i64,
}

impl ServerConfigManager {
    pub fn new() -> Self {
        let home = home_dir();
        let settings = read_json(&home.join("settings.json"), json!({}));
        let keybindings =
            serde_json::from_value(read_json(&home.join("keybindings.json"), json!([])))
                .unwrap_or_default();
        let (events, _) = broadcast::channel(256);
        Self {
            state: Arc::new(Mutex::new(ConfigState {
                settings,
                keybindings,
                version: 1,
            })),
            events,
            home,
        }
    }

    fn settings_path(&self) -> PathBuf {
        self.home.join("settings.json")
    }

    fn keybindings_path(&self) -> PathBuf {
        self.home.join("keybindings.json")
    }

    fn settings(&self) -> Value {
        self.state.lock().expect("config lock").settings.clone()
    }

    fn keybindings(&self) -> Vec<KeybindingRule> {
        self.state.lock().expect("config lock").keybindings.clone()
    }

    fn publish(&self, event: Value) {
        let _ = self.events.send(event);
    }

    fn next_version(&self) -> i64 {
        let mut state = self.state.lock().expect("config lock");
        state.version += 1;
        state.version
    }

    fn update_settings(
        &self,
        patch: Value,
        provider_mutation: Option<Value>,
    ) -> Result<Value, RpcError> {
        serde_json::from_value::<ClientServerSettingsPatch>(patch.clone()).map_err(|error| {
            settings_error(
                &self.settings_path(),
                "normalize",
                format!("Invalid settings patch: {error}"),
            )
        })?;
        let patch_object = patch.as_object().cloned().unwrap_or_default();
        let mut next = {
            let state = self.state.lock().expect("config lock");
            let mut next = state.settings.clone();
            merge_patch(&mut next, &patch_object);
            next
        };
        if let Some(mut mutation) = provider_mutation {
            if let Some(object) = mutation.as_object_mut() {
                let operation = object
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let instance_id = object
                    .get("instanceId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if instance_id.is_empty() {
                    return Err(settings_error(
                        &self.settings_path(),
                        "normalize",
                        "Provider instance mutation is missing instanceId",
                    ));
                }
                if !next.is_object() {
                    next = json!({});
                }
                let root = next.as_object_mut().expect("object checked");
                if !root.get("providerInstances").is_some_and(Value::is_object) {
                    root.insert("providerInstances".into(), json!({}));
                }
                let instances = root
                    .get_mut("providerInstances")
                    .and_then(Value::as_object_mut)
                    .expect("providerInstances object");
                match operation {
                    "create" => {
                        if instances.contains_key(&instance_id) {
                            return Err(settings_error(
                                &self.settings_path(),
                                "create-provider-instance",
                                format!("Provider instance '{instance_id}' already exists"),
                            ));
                        }
                        instances.insert(
                            instance_id,
                            object.get("instance").cloned().unwrap_or(Value::Null),
                        );
                    }
                    "upsert" => {
                        instances.insert(
                            instance_id,
                            object.get("instance").cloned().unwrap_or(Value::Null),
                        );
                    }
                    "remove" => {
                        instances.remove(&instance_id);
                    }
                    _ => {
                        return Err(settings_error(
                            &self.settings_path(),
                            "normalize",
                            format!("Unknown provider instance operation '{operation}'"),
                        ))
                    }
                }
            }
        }
        write_json(&self.settings_path(), &next).map_err(|error| {
            settings_error(&self.settings_path(), "write-file", error.to_string())
        })?;
        {
            let mut state = self.state.lock().expect("config lock");
            state.settings = next.clone();
        }
        let version = self.next_version();
        self.publish(json!({
            "version": version,
            "type": "settingsUpdated",
            "payload": {"settings": next},
        }));
        Ok(self.settings())
    }

    fn upsert_keybinding(
        &self,
        input: ServerUpsertKeybindingInput,
    ) -> Result<Vec<Value>, RpcError> {
        if input.key.trim().is_empty() || input.command.trim().is_empty() {
            return Err(RpcError::fail(json!({
                "_tag": "KeybindingsConfigError",
                "configPath": self.keybindings_path(),
                "detail": "Keybinding key and command must be non-empty",
            })));
        }
        let mut keybindings = self.keybindings();
        if let Some(replace) = &input.replace {
            keybindings.retain(|rule| {
                !(rule.key == replace.key
                    && rule.command == replace.command
                    && rule.when == replace.when)
            });
        }
        keybindings.retain(|rule| !(rule.key == input.key && rule.when == input.when));
        if keybindings.len() >= t3rs_contracts::MAX_KEYBINDINGS_COUNT as usize {
            return Err(RpcError::fail(json!({
                "_tag": "KeybindingsConfigError",
                "configPath": self.keybindings_path(),
                "detail": "The keybindings configuration is full",
            })));
        }
        keybindings.push(KeybindingRule {
            key: input.key,
            command: input.command,
            when: input.when,
        });
        self.save_keybindings(keybindings, input.overrides_only == Some(true))
    }

    fn remove_keybinding(
        &self,
        input: ServerRemoveKeybindingInput,
    ) -> Result<Vec<Value>, RpcError> {
        let mut keybindings = self.keybindings();
        keybindings.retain(|rule| {
            !(rule.key == input.key && rule.command == input.command && rule.when == input.when)
        });
        self.save_keybindings(keybindings, input.overrides_only == Some(true))
    }

    fn save_keybindings(
        &self,
        keybindings: Vec<KeybindingRule>,
        overrides_only: bool,
    ) -> Result<Vec<Value>, RpcError> {
        write_json(&self.keybindings_path(), &json!(keybindings)).map_err(|error| {
            RpcError::fail(json!({
                "_tag": "KeybindingsConfigError",
                "configPath": self.keybindings_path(),
                "detail": error.to_string(),
            }))
        })?;
        {
            let mut state = self.state.lock().expect("config lock");
            state.keybindings = keybindings.clone();
        }
        let resolved = resolved_keybindings(&keybindings);
        let version = self.next_version();
        self.publish(json!({
            "version": version,
            "type": "keybindingsUpdated",
            "payload": {"keybindings": resolved, "issues": [], "overridesOnly": overrides_only},
        }));
        Ok(resolved)
    }

    fn config(&self) -> Value {
        let keybindings = self.keybindings();
        let settings = self.settings();
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "windows",
            _ => "linux",
        };
        let arch = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            _ => "other",
        };
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".into());
        let logs = self.home.join("logs");
        let editors = [
            ("cursor", "cursor"),
            ("code", "vscode"),
            ("code-insiders", "vscode-insiders"),
            ("codium", "vscodium"),
            ("zed", "zed"),
        ]
        .into_iter()
        .filter(|(binary, _)| {
            std::env::var_os("PATH").is_some_and(|path| {
                std::env::split_paths(&path).any(|dir| dir.join(binary).is_file())
            })
        })
        .map(|(_, editor)| editor)
        .collect::<Vec<_>>();
        let mut config = json!({
            "environment": {
                "environmentId": "local",
                "label": "Local server",
                "platform": {"os": os, "arch": arch},
                "serverVersion": env!("CARGO_PKG_VERSION"),
                "orchestrationProtocolVersion": 2,
                "capabilities": {},
            },
            "auth": {
                "policy": "unsafe-no-auth",
                "bootstrapMethods": [],
                "sessionMethods": [],
                "sessionCookieName": "t3rs_session",
            },
            "cwd": cwd,
            "keybindingsConfigPath": self.keybindings_path(),
            "keybindings": resolved_keybindings(&keybindings),
            "issues": [],
            "providers": [],
            "availableEditors": editors,
            "observability": {
                "logsDirectoryPath": logs,
                "localTracingEnabled": false,
                "otlpTracesEnabled": false,
                "otlpMetricsEnabled": false,
                "otlpLogsEnabled": false,
            },
            "settings": settings,
            "shellResumeCompletionMarker": true,
            "shellThreadFamilies": true,
            "threadLinkMetadata": true,
            "shellRevealInFileManager": true,
            "threadResumeCompletionMarker": true,
            "threadSnapshotPagination": true,
            "threadFind": true,
            "threadFindProgressive": true,
            "scratchWorkspaceRoot": self.home.join("scratch"),
            "newProjectsRoot": self.home.join("projects"),
            "serverTime": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        });
        if let Ok(hostname) = std::env::var("HOSTNAME") {
            config["hostname"] = json!(hostname);
        }
        config
    }

    fn subscribe(&self) -> RpcReply {
        let receiver = self.events.subscribe();
        let initial = vec![json!({
            "version": 1,
            "type": "snapshot",
            "config": self.config(),
        })]
        .into_iter()
        .collect::<VecDeque<_>>();
        struct State {
            pending: VecDeque<Value>,
            receiver: broadcast::Receiver<Value>,
        }
        let stream = stream::unfold(
            State {
                pending: initial,
                receiver,
            },
            |mut state| async move {
                loop {
                    if let Some(value) = state.pending.pop_front() {
                        return Some((Ok(value), state));
                    }
                    match state.receiver.recv().await {
                        Ok(value) => state.pending.push_back(value),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            },
        );
        RpcReply::Stream(Box::pin(stream))
    }
}

impl Default for ServerConfigManager {
    fn default() -> Self {
        Self::new()
    }
}

fn read_meminfo() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut total = 0u64;
    let mut available = 0u64;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("MemTotal:") => {
                total = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0) * 1024
            }
            Some("MemAvailable:") => {
                available = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0) * 1024
            }
            _ => {}
        }
    }
    (total, available)
}

fn read_cpu_times() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?;
    if !line.starts_with("cpu ") {
        return None;
    }
    let values = line
        .split_whitespace()
        .skip(1)
        .filter_map(|part| part.parse::<u64>().ok())
        .collect::<Vec<_>>();
    let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
    let total = values.iter().sum();
    Some((total, idle))
}

#[cfg(unix)]
fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let mut path_bytes = path.as_os_str().as_bytes().to_vec();
    path_bytes.push(0);
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path_bytes.as_ptr().cast(), &mut stats) } != 0 {
        return None;
    }
    Some((
        stats.f_bavail as u64 * stats.f_frsize as u64,
        stats.f_blocks as u64 * stats.f_frsize as u64,
    ))
}

async fn host_resources(home: PathBuf) -> Result<RpcReply, RpcError> {
    let before = read_cpu_times();
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let after = read_cpu_times();
    let cpu_utilization = match (before, after) {
        (Some((before_total, before_idle)), Some((after_total, after_idle)))
            if after_total > before_total =>
        {
            let total = (after_total - before_total) as f64;
            let idle = after_idle.saturating_sub(before_idle) as f64;
            Some(((total - idle) / total * 100.0).clamp(0.0, 100.0))
        }
        _ => None,
    };
    let (total_memory, available_memory) = read_meminfo();
    let disk = disk_usage(&home);
    let mut value = json!({
        "sampledAt": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0),
        "cpuCount": std::thread::available_parallelism()
            .map(|count| count.get() as u64)
            .unwrap_or(1),
        "availableMemoryBytes": available_memory,
        "totalMemoryBytes": total_memory,
    });
    if let Some(cpu) = cpu_utilization {
        value["cpuUtilization"] = json!(cpu);
    }
    if let Some((free, total)) = disk {
        value["diskFreeBytes"] = json!(free);
        value["diskTotalBytes"] = json!(total);
        value["disks"] =
            json!([{ "mount": home, "freeBytes": free, "totalBytes": total, "isT3Storage": true }]);
    }
    RpcReply::value(value)
}

#[derive(Debug, Clone)]
struct ProcEntry {
    pid: u64,
    ppid: u64,
    pgid: i64,
    state: String,
    start_ticks: u64,
    cpu_ticks: u64,
    rss_bytes: u64,
    command: String,
}

fn read_proc_entry(pid: u64) -> Option<ProcEntry> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let after = stat.get(close + 2..)?;
    let fields = after.split_whitespace().collect::<Vec<_>>();
    if fields.len() < 22 {
        return None;
    }
    let command = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|bytes| {
            bytes
                .split(|byte| *byte == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|command| !command.is_empty())
        .unwrap_or_else(|| {
            stat.get(..close)
                .and_then(|head| head.split_once('('))
                .map(|(_, name)| name.to_string())
                .unwrap_or_default()
        });
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    Some(ProcEntry {
        pid,
        ppid: fields.get(1)?.parse().ok()?,
        pgid: fields.get(2)?.parse().ok()?,
        state: fields.first()?.to_string(),
        start_ticks: fields.get(19)?.parse().ok()?,
        cpu_ticks: fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?,
        rss_bytes: fields
            .get(21)?
            .parse::<u64>()
            .ok()?
            .saturating_mul(page_size),
        command,
    })
}

fn process_diagnostics() -> Result<RpcReply, RpcError> {
    let server_pid = std::process::id() as u64;
    let mut entries = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir("/proc") {
        for entry in read_dir.flatten() {
            if let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u64>().ok())
            {
                if let Some(process) = read_proc_entry(pid) {
                    entries.push(process);
                }
            }
        }
    }
    let uptime = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let mut children: std::collections::BTreeMap<u64, Vec<u64>> = std::collections::BTreeMap::new();
    for entry in &entries {
        children.entry(entry.ppid).or_default().push(entry.pid);
    }
    let mut selected = Vec::new();
    let mut stack = vec![(server_pid, 0u64)];
    let mut seen = std::collections::BTreeSet::new();
    while let Some((pid, depth)) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if let Some(entry) = entries.iter().find(|entry| entry.pid == pid) {
            selected.push((depth, entry.clone()));
        }
        if let Some(child_pids) = children.get(&pid) {
            for child in child_pids {
                stack.push((*child, depth + 1));
            }
        }
    }
    selected.sort_by_key(|(depth, entry)| (*depth, entry.pid));
    let mut total_rss = 0u64;
    let mut total_cpu = 0.0f64;
    let processes = selected
        .into_iter()
        .map(|(depth, entry)| {
            let process_age_seconds =
                (uptime - entry.start_ticks as f64 / ticks_per_second).max(0.001);
            let cpu_percent =
                (entry.cpu_ticks as f64 / ticks_per_second) / process_age_seconds * 100.0;
            let elapsed_seconds = process_age_seconds as u64;
            total_rss += entry.rss_bytes;
            total_cpu += cpu_percent;
            json!({
                "pid": entry.pid,
                "startTimeMs": now_ms.saturating_sub(elapsed_seconds * 1000),
                "ppid": entry.ppid,
                "pgid": {"_tag": "Some", "value": entry.pgid},
                "status": entry.state,
                "cpuPercent": cpu_percent,
                "rssBytes": entry.rss_bytes,
                "elapsed": format!("{}s", elapsed_seconds),
                "command": entry.command,
                "depth": depth,
                "childPids": children.get(&entry.pid).cloned().unwrap_or_default(),
            })
        })
        .collect::<Vec<_>>();
    RpcReply::value(json!({
        "serverPid": server_pid,
        "readAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "processCount": processes.len(),
        "totalRssBytes": total_rss,
        "totalCpuPercent": total_cpu,
        "processes": processes,
        "error": {"_tag": "None"},
    }))
}

fn empty(payload: Value) -> Result<Value, RpcError> {
    serde_json::from_value::<Map<String, Value>>(payload)
        .map_err(|error| RpcError::die(error.to_string()))
        .map(|_| Value::Object(Map::new()))
}

/// Registers server configuration and settings methods.
pub fn register(router: &mut RpcRouter<()>, manager: ServerConfigManager) {
    let get_manager = manager.clone();
    router
        .register(
            "server.getConfig",
            move |_call: RpcCall<()>, _payload: Value| {
                let manager = get_manager.clone();
                async move { RpcReply::value(manager.config()) }
            },
        )
        .expect("server.getConfig is a declared RPC");
    let subscribe_manager = manager.clone();
    router
        .register(
            "subscribeServerConfig",
            move |_call: RpcCall<()>, payload: Value| {
                let manager = subscribe_manager.clone();
                async move {
                    let _input = decode_payload::<SubscribeServerConfigRpcPayload>(payload)?;
                    Ok(manager.subscribe())
                }
            },
        )
        .expect("subscribeServerConfig is a declared RPC");
    let settings_manager = manager.clone();
    router
        .register(
            "server.getSettings",
            move |_call: RpcCall<()>, _payload: Value| {
                let manager = settings_manager.clone();
                async move { RpcReply::value(manager.settings()) }
            },
        )
        .expect("server.getSettings is a declared RPC");
    let update_manager = manager.clone();
    router
        .register(
            "server.updateSettings",
            move |_call: RpcCall<()>, payload: Value| {
                let manager = update_manager.clone();
                async move {
                    let mut input = decode_payload::<Value>(payload)?;
                    let patch = input
                        .as_object_mut()
                        .and_then(|object| object.remove("patch"))
                        .unwrap_or_else(|| json!({}));
                    let mutation = input
                        .as_object_mut()
                        .and_then(|object| object.remove("providerInstanceMutation"));
                    RpcReply::value(manager.update_settings(patch, mutation)?)
                }
            },
        )
        .expect("server.updateSettings is a declared RPC");
    let upsert_manager = manager.clone();
    router
        .register(
            "server.upsertKeybinding",
            move |_call: RpcCall<()>, payload: Value| {
                let manager = upsert_manager.clone();
                async move {
                    let input = decode_payload::<ServerUpsertKeybindingInput>(payload)?;
                    let keybindings = manager.upsert_keybinding(input)?;
                    RpcReply::value(json!({"keybindings": keybindings, "issues": []}))
                }
            },
        )
        .expect("server.upsertKeybinding is a declared RPC");
    let remove_manager = manager.clone();
    router
        .register(
            "server.removeKeybinding",
            move |_call: RpcCall<()>, payload: Value| {
                let manager = remove_manager.clone();
                async move {
                    let input = decode_payload::<ServerRemoveKeybindingInput>(payload)?;
                    let keybindings = manager.remove_keybinding(input)?;
                    RpcReply::value(json!({"keybindings": keybindings, "issues": []}))
                }
            },
        )
        .expect("server.removeKeybinding is a declared RPC");
    let host_manager = manager.clone();
    router
        .register(
            "server.getHostResources",
            move |_call: RpcCall<()>, _payload: Value| {
                let home = host_manager.home.clone();
                async move { host_resources(home).await }
            },
        )
        .expect("server.getHostResources is a declared RPC");
    router
        .register(
            "server.getProcessDiagnostics",
            |_call: RpcCall<()>, payload: Value| async move {
                empty(payload)?;
                process_diagnostics()
            },
        )
        .expect("server.getProcessDiagnostics is a declared RPC");
    router
        .register(
            "server.getProcessResourceHistory",
            |_call: RpcCall<()>, payload: Value| async move {
                let input = decode_payload::<Value>(payload)?;
                let window = input
                    .get("windowMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(900_000);
                let bucket = input
                    .get("bucketMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(60_000);
                RpcReply::value(json!({
                    "readAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    "windowMs": window,
                    "bucketMs": bucket,
                    "sampleIntervalMs": 1_000,
                    "retainedSampleCount": 0,
                    "totalCpuSecondsApprox": 0.0,
                    "buckets": [],
                    "topProcesses": [],
                    "error": {"_tag": "None"},
                }))
            },
        )
        .expect("server.getProcessResourceHistory is a declared RPC");
    router
        .register(
            "server.getResourceTelemetryHistory",
            |_call: RpcCall<()>, payload: Value| async move {
                let input = decode_payload::<Value>(payload)?;
                let window = input
                    .get("windowMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(900_000);
                let bucket = input
                    .get("bucketMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(60_000);
                RpcReply::value(json!({
                    "readAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    "windowMs": window,
                    "bucketMs": bucket,
                    "sampleIntervalMs": 1_000,
                    "retainedSampleCount": 0,
                    "buckets": [],
                    "topProcesses": [],
                    "attribution": {"readAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true), "entries": []},
                }))
            },
        )
        .expect("server.getResourceTelemetryHistory is a declared RPC");
    router
        .register(
            "server.getDatabaseStorage",
            |_call: RpcCall<()>, payload: Value| async move {
                empty(payload)?;
                Ok(RpcReply::Stream(Box::pin(stream::once(async {
                    Ok(Value::Null)
                }))))
            },
        )
        .expect("server.getDatabaseStorage is a declared RPC");
}
