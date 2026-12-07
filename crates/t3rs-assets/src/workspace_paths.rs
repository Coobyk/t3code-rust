//! Workspace roots and the paths below them.

use std::path::{Path, PathBuf};

use crate::path_util::{expand_home_path, normalize_lexically, resolve};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspacePathsError {
    #[error("Workspace root does not exist: {normalized_workspace_root}")]
    RootNotExists {
        workspace_root: String,
        normalized_workspace_root: String,
    },
    #[error(
        "Failed to stat workspace root '{normalized_workspace_root}' during 'validate-existing'."
    )]
    RootStatFailed {
        workspace_root: String,
        normalized_workspace_root: String,
        cause: String,
    },
    #[error("Workspace root is not a directory: {normalized_workspace_root}")]
    RootNotDirectory {
        workspace_root: String,
        normalized_workspace_root: String,
    },
    #[error("Workspace file path must be relative to the project root: {relative_path}")]
    PathOutsideRoot {
        workspace_root: String,
        relative_path: String,
    },
}

impl WorkspacePathsError {
    /// The error as clients receive it inside an asset error's `cause`.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::RootNotExists {
                workspace_root,
                normalized_workspace_root,
            } => serde_json::json!({
                "_tag": "WorkspaceRootNotExistsError",
                "workspaceRoot": workspace_root,
                "normalizedWorkspaceRoot": normalized_workspace_root,
            }),
            Self::RootStatFailed {
                workspace_root,
                normalized_workspace_root,
                cause,
            } => serde_json::json!({
                "_tag": "WorkspaceRootStatFailedError",
                "workspaceRoot": workspace_root,
                "normalizedWorkspaceRoot": normalized_workspace_root,
                "phase": "validate-existing",
                "cause": cause,
            }),
            Self::RootNotDirectory {
                workspace_root,
                normalized_workspace_root,
            } => serde_json::json!({
                "_tag": "WorkspaceRootNotDirectoryError",
                "workspaceRoot": workspace_root,
                "normalizedWorkspaceRoot": normalized_workspace_root,
            }),
            Self::PathOutsideRoot {
                workspace_root,
                relative_path,
            } => serde_json::json!({
                "_tag": "WorkspacePathOutsideRootError",
                "workspaceRoot": workspace_root,
                "relativePath": relative_path,
            }),
        }
    }
}

/// An absolute, lexically normalized path; relative input is taken from the working directory.
pub fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return normalize_lexically(path);
    }
    let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    resolve(&base, path)
}

/// The absolute form of an existing workspace directory, with `~` expanded.
pub async fn normalize_workspace_root(
    workspace_root: &str,
    home: &Path,
) -> Result<PathBuf, WorkspacePathsError> {
    let normalized = absolute(Path::new(&expand_home_path(workspace_root.trim(), home)));
    let normalized_workspace_root = normalized.to_string_lossy().into_owned();
    let workspace_root = workspace_root.to_owned();
    match tokio::fs::metadata(&normalized).await {
        Ok(metadata) if metadata.is_dir() => Ok(normalized),
        Ok(_) => Err(WorkspacePathsError::RootNotDirectory {
            workspace_root,
            normalized_workspace_root,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(WorkspacePathsError::RootNotExists {
                workspace_root,
                normalized_workspace_root,
            })
        }
        Err(error) => Err(WorkspacePathsError::RootStatFailed {
            workspace_root,
            normalized_workspace_root,
            cause: error.to_string(),
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspacePath {
    pub absolute_path: PathBuf,
    /// Below the root, with `/` separators.
    pub relative_path: String,
}

/// Resolves a relative path strictly below the root. Lexical only: links are the caller's to
/// check.
pub fn resolve_relative_path_within_root(
    workspace_root: &Path,
    relative_path: &str,
) -> Result<ResolvedWorkspacePath, WorkspacePathsError> {
    let outside = || WorkspacePathsError::PathOutsideRoot {
        workspace_root: workspace_root.to_string_lossy().into_owned(),
        relative_path: relative_path.to_owned(),
    };
    if Path::new(relative_path).is_absolute() {
        return Err(outside());
    }
    let root = normalize_lexically(workspace_root);
    let absolute_path = resolve(&root, Path::new(relative_path));
    let below = absolute_path.strip_prefix(&root).map_err(|_| outside())?;
    let segments: Vec<&str> = below
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<_>>()
        .ok_or_else(outside)?;
    if segments.is_empty() {
        return Err(outside());
    }
    Ok(ResolvedWorkspacePath {
        relative_path: segments.join("/"),
        absolute_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_paths_below_the_root() {
        let resolved =
            resolve_relative_path_within_root(Path::new("/w"), "a/./b/../c.png").unwrap();
        assert_eq!(resolved.absolute_path, Path::new("/w/a/c.png"));
        assert_eq!(resolved.relative_path, "a/c.png");
    }

    #[test]
    fn rejects_paths_at_or_outside_the_root() {
        for path in [
            "",
            ".",
            "a/..",
            "..",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "/w/a",
        ] {
            assert!(
                matches!(
                    resolve_relative_path_within_root(Path::new("/w"), path),
                    Err(WorkspacePathsError::PathOutsideRoot { .. })
                ),
                "{path}"
            );
        }
        // A sibling whose name merely starts with the root's.
        assert!(resolve_relative_path_within_root(Path::new("/w"), "../w2/x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn backslash_is_a_file_name_character_on_posix() {
        let resolved = resolve_relative_path_within_root(Path::new("/w"), "a\\..\\b").unwrap();
        assert_eq!(resolved.relative_path, "a\\..\\b");
    }

    #[tokio::test]
    async fn normalizes_existing_directories() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("proj")).unwrap();
        std::fs::write(home.join("file"), b"x").unwrap();

        assert_eq!(
            normalize_workspace_root("  ~/proj/../proj ", &home)
                .await
                .unwrap(),
            home.join("proj")
        );
        assert!(matches!(
            normalize_workspace_root("~/missing", &home).await,
            Err(WorkspacePathsError::RootNotExists { .. })
        ));
        let error = normalize_workspace_root("~/file", &home).await.unwrap_err();
        assert!(matches!(
            error,
            WorkspacePathsError::RootNotDirectory { .. }
        ));
        assert_eq!(error.to_json()["_tag"], "WorkspaceRootNotDirectoryError");
    }
}
