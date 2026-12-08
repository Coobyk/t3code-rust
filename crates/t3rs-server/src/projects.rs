//! Project filesystem RPC handlers.
//!
//! This is the first service-backed slice of the upstream workspace filesystem API. It
//! preserves the wire shapes and the important safety invariant that writes stay inside the
//! workspace; indexed search, nested-worktree special cases and symlink-cycle presentation are
//! still being ported.

use std::cmp::min;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use ignore::{DirEntry, WalkBuilder};
use serde_json::{json, Value};
use t3rs_contracts::{
    ProjectListEntriesInput, ProjectListIgnoredFilesInput, ProjectReadFileInput,
    ProjectSearchContentsInput, ProjectSearchEntriesInput, ProjectSearchEntriesInputKind,
    ProjectWriteFileInput,
};

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

const READ_FILE_MAX_BYTES: usize = 1024 * 1024;
const LIST_LIMIT: usize = 2_000;
const SEARCH_SCAN_LIMIT: usize = 50_000;

fn fail(tag: &str, message: impl Into<String>, extra: Value) -> RpcError {
    let mut object = serde_json::Map::new();
    object.insert("_tag".into(), tag.into());
    object.insert("message".into(), message.into().into());
    if let Value::Object(extra) = extra {
        object.extend(extra);
    }
    RpcError::fail(Value::Object(object))
}

fn workspace_error(tag: &str, cwd: &str, message: impl Into<String>) -> RpcError {
    fail(
        tag,
        message,
        json!({"cwd": cwd, "failure": "operation_failed"}),
    )
}

fn root(cwd: &str, tag: &str) -> Result<PathBuf, RpcError> {
    let path = Path::new(cwd);
    let root = path.canonicalize().map_err(|error| {
        workspace_error(
            tag,
            cwd,
            format!("Workspace root '{cwd}' cannot be resolved: {error}"),
        )
    })?;
    if !root.is_dir() {
        return Err(workspace_error(
            tag,
            cwd,
            format!("Workspace root '{cwd}' is not a directory"),
        ));
    }
    Ok(root)
}

fn clean_relative(relative: &str, tag: &str, cwd: &str) -> Result<PathBuf, RpcError> {
    let mut out = PathBuf::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => {
                return Err(fail(
                    tag,
                    format!("Path '{relative}' escapes the workspace root"),
                    json!({"cwd": cwd, "relativePath": relative, "failure": "workspace_path_outside_root"}),
                ))
            }
        }
    }
    Ok(out)
}

fn resolve_existing(
    root: &Path,
    relative: &str,
    tag: &str,
    cwd: &str,
) -> Result<(PathBuf, String), RpcError> {
    let clean = clean_relative(relative, tag, cwd)?;
    let target = root.join(&clean).canonicalize().map_err(|error| {
        workspace_error(
            tag,
            cwd,
            format!("Path '{relative}' cannot be resolved: {error}"),
        )
    })?;
    if !target.starts_with(root) {
        return Err(fail(
            tag,
            format!("Path '{relative}' resolves outside the workspace root"),
            json!({"cwd": cwd, "relativePath": relative, "failure": "resolved_path_outside_root"}),
        ));
    }
    Ok((target, clean.to_string_lossy().replace('\\', "/")))
}

fn resolve_write(root: &Path, relative: &str, cwd: &str) -> Result<(PathBuf, String), RpcError> {
    let tag = "ProjectWriteFileError";
    let clean = clean_relative(relative, tag, cwd)?;
    if clean.as_os_str().is_empty() {
        return Err(workspace_error(tag, cwd, "Cannot write the workspace root"));
    }
    // Never write into Git metadata: hooks and config can execute later.
    if clean
        .components()
        .any(|part| matches!(part, Component::Normal(name) if name == ".git"))
    {
        return Err(fail(
            tag,
            format!("Path '{relative}' resolves outside the workspace root"),
            json!({"cwd": cwd, "relativePath": relative, "failure": "resolved_path_outside_root"}),
        ));
    }
    let target = root.join(&clean);
    // Resolve the nearest existing ancestor, then append the still-missing suffix. This mirrors
    // upstream: missing descendants may be created, but a dangling symlink is an error rather
    // than a path that can be replaced safely.
    let mut ancestor = target.clone();
    let mut missing = Vec::new();
    let mut real_target = loop {
        match ancestor.canonicalize() {
            Ok(mut real) => {
                for part in missing.iter().rev() {
                    real.push(part);
                }
                break real;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(&ancestor).is_ok() {
                    return Err(workspace_error(
                        tag,
                        cwd,
                        format!("Path '{relative}' contains a dangling symlink"),
                    ));
                }
                match ancestor.file_name().map(|name| name.to_os_string()) {
                    Some(name) => {
                        missing.push(name);
                        ancestor.pop();
                    }
                    None => {
                        return Err(workspace_error(
                            tag,
                            cwd,
                            format!("Parent directory cannot be resolved: {error}"),
                        ))
                    }
                }
            }
            Err(error) => {
                return Err(workspace_error(
                    tag,
                    cwd,
                    format!("Parent directory cannot be resolved: {error}"),
                ))
            }
        }
    };
    // If the final path exists as a symlink, writes go to its resolved target only when that
    // target stays inside the workspace. The actual write uses O_NOFOLLOW on the resolved path.
    if fs::symlink_metadata(&target)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        real_target = target.canonicalize().map_err(|error| {
            workspace_error(
                tag,
                cwd,
                format!("Path '{relative}' contains a dangling symlink: {error}"),
            )
        })?;
    }
    if !real_target.starts_with(root) {
        return Err(fail(
            tag,
            format!("Path '{relative}' resolves outside the workspace root"),
            json!({"cwd": cwd, "relativePath": relative, "failure": "resolved_path_outside_root"}),
        ));
    }
    Ok((real_target, clean.to_string_lossy().replace('\\', "/")))
}

fn entry_kind(entry: &DirEntry) -> Option<&'static str> {
    let ty = entry.file_type()?;
    if ty.is_file() {
        Some("file")
    } else if ty.is_dir() {
        Some("directory")
    } else {
        None
    }
}

fn read_file(input: ProjectReadFileInput) -> Result<RpcReply, RpcError> {
    let tag = "ProjectReadFileError";
    let root = root(&input.cwd, tag)?;
    let clean = clean_relative(&input.relative_path, tag, &input.cwd)?;
    let relative = clean.to_string_lossy().replace('\\', "/");
    let logical = root.join(&clean);
    let absent = || {
        RpcReply::value(json!({
            "relativePath": relative,
            "contents": "",
            "byteLength": 0,
            "truncated": false,
            "exists": false,
        }))
    };
    let real = match logical.canonicalize() {
        Ok(real) => real,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if input.allow_missing == Some(true) {
                // A dangling link exists but cannot resolve; it is not an absent file.
                if fs::symlink_metadata(&logical).is_err() {
                    return absent();
                }
            }
            return Err(workspace_error(
                tag,
                &input.cwd,
                format!("Path '{}' cannot be resolved: {error}", input.relative_path),
            ));
        }
        Err(error) => {
            return Err(workspace_error(
                tag,
                &input.cwd,
                format!("Path '{}' cannot be resolved: {error}", input.relative_path),
            ))
        }
    };
    if !real.is_file() {
        return Err(fail(
            tag,
            format!("Path '{}' is not a file", input.relative_path),
            json!({"cwd": input.cwd, "relativePath": input.relative_path, "failure": "path_not_file"}),
        ));
    }
    let bytes = fs::read(&real).map_err(|error| {
        workspace_error(
            tag,
            &input.cwd,
            format!("Failed to read '{}': {error}", input.relative_path),
        )
    })?;
    let truncated = bytes.len() > READ_FILE_MAX_BYTES;
    let bytes = &bytes[..min(bytes.len(), READ_FILE_MAX_BYTES)];
    if bytes.contains(&0) {
        return Err(fail(
            tag,
            format!(
                "Workspace file '{}' is binary and cannot be previewed as text",
                input.relative_path
            ),
            json!({"cwd": input.cwd, "relativePath": input.relative_path, "failure": "binary_file"}),
        ));
    }
    // Match upstream streaming decode: a truncated multi-byte character at the byte cap is
    // dropped, while invalid UTF-8 inside the retained bytes remains a binary-file error.
    let valid_len = match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) if truncated && error.error_len().is_none() => error.valid_up_to(),
        Err(_) => {
            return Err(fail(
                tag,
                format!(
                    "Workspace file '{}' is not valid UTF-8",
                    input.relative_path
                ),
                json!({"cwd": input.cwd, "relativePath": input.relative_path, "failure": "binary_file"}),
            ))
        }
    };
    let contents = std::str::from_utf8(&bytes[..valid_len]).unwrap_or_default();
    let outside_root = !real.starts_with(&root);
    let mut result = json!({
        "relativePath": relative,
        "contents": contents,
        "byteLength": if truncated { fs::metadata(&real).map(|m| m.len()).unwrap_or(bytes.len() as u64) } else { valid_len as u64 },
        "truncated": truncated,
    });
    if outside_root {
        result["readOnly"] = json!(true);
    }
    RpcReply::value(result)
}

fn write_file(input: ProjectWriteFileInput) -> Result<RpcReply, RpcError> {
    let tag = "ProjectWriteFileError";
    let root = root(&input.cwd, tag)?;
    let (path, relative) = resolve_write(&root, &input.relative_path, &input.cwd)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            workspace_error(
                tag,
                &input.cwd,
                format!("Failed to create parent directories: {error}"),
            )
        })?;
    }
    let mut bytes = input.contents.into_bytes();
    // readFile decodes a UTF-8 BOM away; preserve it when an editor save replaces the file.
    if !bytes.starts_with(&[0xef, 0xbb, 0xbf]) && path.is_file() {
        if let Ok(existing) = fs::read(&path) {
            if existing.starts_with(&[0xef, 0xbb, 0xbf]) {
                bytes.splice(0..0, [0xef, 0xbb, 0xbf]);
            }
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&path).map_err(|error| {
        workspace_error(
            tag,
            &input.cwd,
            format!("Failed to open '{}' for writing: {error}", relative),
        )
    })?;
    file.write_all(&bytes).map_err(|error| {
        workspace_error(
            tag,
            &input.cwd,
            format!("Failed to write '{}': {error}", relative),
        )
    })?;
    RpcReply::value(json!({"relativePath": relative}))
}

fn list_entries(input: ProjectListEntriesInput) -> Result<RpcReply, RpcError> {
    let tag = "ProjectListEntriesError";
    let root = root(&input.cwd, tag)?;
    let directory = input.directory_path.unwrap_or_default();
    let (directory, base) = if directory.is_empty() {
        (root.clone(), String::new())
    } else {
        resolve_existing(&root, &directory, tag, &input.cwd)?
    };
    if !directory.is_dir() {
        return Err(workspace_error(
            tag,
            &input.cwd,
            format!("'{}' is not a directory", directory.display()),
        ));
    }
    let mut entries = Vec::new();
    let children = fs::read_dir(&directory).map_err(|error| {
        workspace_error(
            tag,
            &input.cwd,
            format!("Failed to list directory: {error}"),
        )
    })?;
    for child in children.flatten() {
        if child.file_name() == ".git" {
            continue;
        }
        let file_type = child.file_type().ok();
        let kind = if file_type.is_some_and(|ty| ty.is_dir()) {
            "directory"
        } else if file_type.is_some_and(|ty| ty.is_file()) {
            "file"
        } else {
            continue;
        };
        let path = if base.is_empty() {
            child.file_name().to_string_lossy().into_owned()
        } else {
            format!("{base}/{}", child.file_name().to_string_lossy())
        };
        entries.push(json!({"path": path, "kind": kind}));
        if entries.len() >= LIST_LIMIT {
            return RpcReply::value(json!({"entries": entries, "truncated": true}));
        }
    }
    entries.sort_by_key(|entry| entry["path"].as_str().unwrap_or_default().to_owned());
    RpcReply::value(json!({"entries": entries, "truncated": false}))
}

fn list_ignored_files(input: ProjectListIgnoredFilesInput) -> Result<RpcReply, RpcError> {
    let tag = "ProjectListEntriesError";
    let root = root(&input.cwd, tag)?;
    let query = input.query.unwrap_or_default().to_lowercase();
    // `--directory` reports ignored-only folders as a trailing-slash entry; those are build
    // folders, not configuration files a user can copy. `-z` preserves arbitrary file names.
    let output = Command::new("git")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("ls-files")
        .args([
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
            "-z",
        ])
        .current_dir(&root)
        .output();
    let Ok(output) = output else {
        return RpcReply::value(json!({"files": [], "truncated": false}));
    };
    if !output.status.success() {
        return RpcReply::value(json!({"files": [], "truncated": false}));
    }
    let mut paths = output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .filter(|entry| !entry.is_empty() && !entry.ends_with('/'))
        .filter(|entry| entry.to_lowercase().contains(&query))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    paths.sort();
    let truncated = paths.len() > 200;
    paths.truncate(200);
    let files = paths
        .into_iter()
        .filter_map(|relative| {
            let metadata = fs::symlink_metadata(root.join(&relative)).ok()?;
            metadata
                .is_file()
                .then(|| json!({"path": relative, "byteLength": metadata.len()}))
        })
        .collect::<Vec<_>>();
    RpcReply::value(json!({"files": files, "truncated": truncated}))
}

fn walk_entries(cwd: &str) -> Result<Vec<(String, &'static str, bool)>, RpcError> {
    let root = root(cwd, "ProjectSearchEntriesError")?;
    let mut output = Vec::new();
    let mut walker = WalkBuilder::new(&root);
    walker
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .follow_links(false);
    for item in walker.build().flatten() {
        if item.path() == root {
            continue;
        }
        let Some(kind) = entry_kind(&item) else {
            continue;
        };
        let Ok(relative) = item.path().strip_prefix(&root) else {
            continue;
        };
        output.push((
            relative.to_string_lossy().replace('\\', "/"),
            kind,
            item.path().is_symlink(),
        ));
        if output.len() >= SEARCH_SCAN_LIMIT {
            break;
        }
    }
    Ok(output)
}

fn search_entries(input: ProjectSearchEntriesInput) -> Result<RpcReply, RpcError> {
    let query = input.query.trim().replace('\\', "/");
    let query_lower = query.trim_start_matches("./").to_lowercase();
    let wanted = walk_entries(&input.cwd)?;
    let mut entries = Vec::new();
    for (path, kind, _) in wanted {
        if query_lower.is_empty() || path.to_lowercase().contains(&query_lower) {
            if input.kind.as_ref().is_some_and(|wanted| {
                (matches!(wanted, ProjectSearchEntriesInputKind::File) && kind != "file")
                    || (matches!(wanted, ProjectSearchEntriesInputKind::Directory)
                        && kind != "directory")
            }) {
                continue;
            }
            if input.image_only == Some(true)
                && !matches!(
                    Path::new(&path)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_lowercase())
                        .as_deref(),
                    Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "svg" | "bmp" | "ico")
                )
            {
                continue;
            }
            entries.push(json!({"path": path, "kind": kind, "ignored": false}));
            if entries.len() as u64 >= input.limit {
                return RpcReply::value(json!({"entries": entries, "truncated": true}));
            }
        }
    }
    RpcReply::value(json!({"entries": entries, "truncated": false}))
}

fn search_contents(input: ProjectSearchContentsInput) -> Result<RpcReply, RpcError> {
    let mut matches = Vec::new();
    let mut regex_fallback_error = None;
    let regex = if input.use_regex {
        match regex::RegexBuilder::new(&input.query)
            .case_insensitive(!input.case_sensitive)
            .build()
        {
            Ok(regex) => Some(regex),
            Err(error) => {
                regex_fallback_error = Some(error.to_string());
                None
            }
        }
    } else {
        None
    };
    let needle = if input.case_sensitive {
        input.query.clone()
    } else {
        input.query.to_lowercase()
    };
    for (path, kind, _) in walk_entries(&input.cwd)? {
        if kind != "file" {
            continue;
        }
        let Ok(bytes) = fs::read(Path::new(&input.cwd).join(&path)) else {
            continue;
        };
        if bytes.contains(&0) || bytes.len() > READ_FILE_MAX_BYTES {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for (line_index, line) in text.lines().enumerate() {
            let ranges = if let Some(regex) = &regex {
                regex
                    .find_iter(line)
                    .map(|m| json!({"start": m.start(), "end": m.end()}))
                    .collect::<Vec<_>>()
            } else {
                let haystack = if input.case_sensitive {
                    line.to_owned()
                } else {
                    line.to_lowercase()
                };
                let mut ranges = Vec::new();
                let mut offset = 0;
                while let Some(found) = haystack[offset..].find(&needle) {
                    let start = offset + found;
                    let end = start + needle.len();
                    let whole_word = |position: isize| {
                        position < 0
                            || !haystack
                                .as_bytes()
                                .get(position as usize)
                                .is_some_and(u8::is_ascii_alphanumeric)
                    };
                    if !input.whole_word
                        || (whole_word(start as isize - 1) && whole_word(end as isize))
                    {
                        ranges.push(json!({"start": start, "end": end}));
                    }
                    offset = end.max(start + 1);
                }
                ranges
            };
            if !ranges.is_empty() {
                matches.push(json!({"path": path, "lineNumber": line_index + 1, "lineContent": line, "matchRanges": ranges}));
                if matches.len() as u64 >= input.limit {
                    return RpcReply::value(
                        json!({"matches": matches, "truncated": true, "regexFallbackError": regex_fallback_error}),
                    );
                }
            }
        }
    }
    RpcReply::value(
        json!({"matches": matches, "truncated": false, "regexFallbackError": regex_fallback_error}),
    )
}

fn json_payload<T: serde::de::DeserializeOwned>(payload: Value) -> Result<T, RpcError> {
    decode_payload(payload)
}

/// Registers the project filesystem methods implemented so far.
pub fn register(router: &mut RpcRouter<()>) {
    macro_rules! method {
        ($name:literal, $input:ty, $handler:expr) => {
            router
                .register($name, |_call: RpcCall<()>, payload: Value| async move {
                    let input = json_payload::<$input>(payload)?;
                    $handler(input)
                })
                .expect(concat!($name, " is a declared RPC"));
        };
    }
    method!("projects.readFile", ProjectReadFileInput, read_file);
    method!("projects.writeFile", ProjectWriteFileInput, write_file);
    method!(
        "projects.listEntries",
        ProjectListEntriesInput,
        list_entries
    );
    method!(
        "projects.listIgnoredFiles",
        ProjectListIgnoredFilesInput,
        list_ignored_files
    );
    method!(
        "projects.searchEntries",
        ProjectSearchEntriesInput,
        search_entries
    );
    method!(
        "projects.searchContents",
        ProjectSearchContentsInput,
        search_contents
    );
}
