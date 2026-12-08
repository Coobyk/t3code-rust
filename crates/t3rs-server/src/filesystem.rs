//! Host filesystem browsing and metadata RPCs.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use t3rs_contracts::{FilesystemBrowseInput, FilesystemGetMetadataInput};

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

fn fail(tag: &str, message: impl Into<String>, extra: Value) -> RpcError {
    let mut object = serde_json::Map::new();
    object.insert("_tag".into(), tag.into());
    object.insert("message".into(), message.into().into());
    if let Value::Object(extra) = extra {
        object.extend(extra);
    }
    RpcError::fail(Value::Object(object))
}

fn display_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().into_owned();
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    text
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn resolve_browse(input: &FilesystemBrowseInput) -> Result<PathBuf, RpcError> {
    let partial = input.partial_path.as_str();
    if partial.len() > 1 && partial.as_bytes()[1] == b':' {
        return Err(fail(
            "FilesystemBrowseError",
            "Windows paths are not supported on this host",
            json!({"partialPath": partial, "cwd": input.cwd, "failure": "windows_path_unsupported", "platform": std::env::consts::OS}),
        ));
    }
    if partial == "~" || partial.starts_with("~/") || partial.starts_with("~\\") {
        return Ok(home().join(&partial[2..]));
    }
    if partial.starts_with("./") || partial.starts_with("../") || partial == "." || partial == ".."
    {
        let Some(cwd) = input.cwd.as_deref().filter(|cwd| !cwd.is_empty()) else {
            return Err(fail(
                "FilesystemBrowseError",
                "A current project is required for a relative path",
                json!({"partialPath": partial, "failure": "current_project_required"}),
            ));
        };
        return Ok(Path::new(cwd).join(partial));
    }
    Ok(PathBuf::from(partial))
}

fn browse(input: FilesystemBrowseInput) -> Result<RpcReply, RpcError> {
    let resolved = resolve_browse(&input)?;
    let ends_separator = input.partial_path.ends_with('/')
        || input.partial_path.ends_with('\\')
        || input.partial_path == "~";
    let (parent, prefix) = if ends_separator {
        (resolved, String::new())
    } else {
        (
            resolved.parent().unwrap_or(Path::new("/")).to_path_buf(),
            resolved
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
    };
    let dirents = match fs::read_dir(&parent) {
        Ok(dirents) => dirents,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::PermissionDenied) => {
            return RpcReply::value(json!({"parentPath": display_path(&parent), "entries": []}))
        }
        Err(error) => {
            return Err(fail(
                "FilesystemBrowseError",
                format!("Failed to read '{}': {error}", parent.display()),
                json!({"partialPath": input.partial_path, "cwd": input.cwd, "failure": "read_directory_failed", "parentPath": parent, "pathMissing": error.kind() == std::io::ErrorKind::NotFound}),
            ))
        }
    };
    let show_hidden = ends_separator || prefix.starts_with('.');
    let lower_prefix = prefix.to_lowercase();
    let mut entries = Vec::new();
    for child in dirents.flatten() {
        let name = child.file_name().to_string_lossy().into_owned();
        if !name.to_lowercase().starts_with(&lower_prefix)
            || (!show_hidden && name.starts_with('.'))
            || name.trim_end() != name
        {
            continue;
        }
        let full_path = parent.join(&name);
        let is_directory = child.file_type().map(|ty| ty.is_dir()).unwrap_or(false)
            || (child.file_type().map(|ty| ty.is_symlink()).unwrap_or(false)
                && fs::metadata(&full_path)
                    .map(|meta| meta.is_dir())
                    .unwrap_or(false));
        if is_directory {
            entries.push(json!({"name": name, "fullPath": full_path}));
        }
    }
    entries.sort_by_key(|entry| {
        entry["fullPath"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
    });
    RpcReply::value(json!({"parentPath": display_path(&parent), "entries": entries}))
}

fn magic_mime(path: &Path) -> Option<&'static str> {
    let bytes = fs::read(path).ok()?;
    let head = bytes.get(..bytes.len().min(16))?;
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if head.starts_with(b"%PDF-") {
        Some("application/pdf")
    } else if head.starts_with(b"PK\x03\x04") {
        Some("application/zip")
    } else if head.starts_with(b"\x7fELF") {
        Some("application/x-elf")
    } else {
        None
    }
}

fn metadata(input: FilesystemGetMetadataInput) -> Result<RpcReply, RpcError> {
    let entries = input
        .paths
        .iter()
        .map(|requested| {
            let path = Path::new(requested);
            if !path.is_absolute() {
                return Value::Null;
            }
            let Ok(metadata) = fs::metadata(path) else {
                return Value::Null;
            };
            if metadata.is_dir() {
                json!({"kind": "directory"})
            } else if metadata.is_file() {
                let mut value = json!({"kind": "file", "byteLength": metadata.len()});
                if path.extension().is_none() && metadata.len() > 0 {
                    if let Some(mime) = magic_mime(path) {
                        value["mimeType"] = json!(mime);
                    }
                }
                value
            } else {
                json!({"kind": "other"})
            }
        })
        .collect::<Vec<_>>();
    RpcReply::value(json!({"entries": entries}))
}

/// Registers host filesystem methods.
pub fn register(router: &mut RpcRouter<()>) {
    macro_rules! method {
        ($name:literal, $input:ty, $handler:expr) => {
            router
                .register($name, |_call: RpcCall<()>, payload: Value| async move {
                    let input = decode_payload::<$input>(payload)?;
                    $handler(input)
                })
                .expect(concat!($name, " is a declared RPC"));
        };
    }
    method!("filesystem.browse", FilesystemBrowseInput, browse);
    method!(
        "filesystem.getMetadata",
        FilesystemGetMetadataInput,
        metadata
    );
}
