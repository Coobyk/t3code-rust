//! Seams to the rest of the server.
//!
//! Asset access needs facts other crates own. Each is a small trait here so
//! this crate neither depends on those crates nor reaches around them, and so
//! tests can use deterministic fakes.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use t3rs_contracts::{NativeAppIconReference, ThreadId, TurnItemId};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A failure in a collaborating service, carried to the client as an error cause.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ServiceError {
    pub message: String,
}

impl ServiceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Extracted text for office documents, stored beside the attachment as `<path>.txt`.
pub trait DocumentText: Send + Sync {
    /// The sidecar path once text exists for `path`; `None` for other file types or on failure.
    fn ensure<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Option<PathBuf>>;
}

/// For deployments without document extraction.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoDocumentText;

impl DocumentText for NoDocumentText {
    fn ensure<'a>(&'a self, _path: &'a Path) -> BoxFuture<'a, Option<PathBuf>> {
        Box::pin(async { None })
    }
}

/// Finds a project's icon file.
pub trait ProjectFaviconResolver: Send + Sync {
    /// The icon for the project at `workspace_root`, honoring a configured override.
    fn resolve_path<'a>(
        &'a self,
        workspace_root: &'a Path,
        override_path: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<PathBuf>, ServiceError>>;

    /// Forgets a cached lookup, such as a miss recorded while the checkout was still cloning.
    fn invalidate<'a>(&'a self, workspace_root: &'a Path) -> BoxFuture<'a, ()>;
}

/// The stored output of a dynamic tool call.
pub trait ToolOutputSource: Send + Sync {
    /// The item's output when it is a dynamic tool item; `Ok(None)` otherwise or when missing.
    fn dynamic_tool_output<'a>(
        &'a self,
        thread_id: &'a ThreadId,
        item_id: &'a TurnItemId,
    ) -> BoxFuture<'a, Result<Option<serde_json::Value>, ServiceError>>;
}

/// Resolves a native application's icon to a PNG on disk.
pub trait NativeAppIcons: Send + Sync {
    fn resolve<'a>(&'a self, app: &'a NativeAppIconReference) -> BoxFuture<'a, Option<PathBuf>>;
}

/// A recognized media URL on a source-control host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceControlMediaUrl {
    /// The host kind, matching a repository identity's provider.
    pub provider_kind: String,
    /// The URL the host's driver fetches, narrowed from the one the client named.
    pub fetch_url: String,
    pub file_name: String,
    /// The bytes behind this URL never change.
    pub immutable: bool,
}

/// Which source-control hosts can serve media through their authenticated driver.
pub trait SourceControlMediaHosts: Send + Sync {
    /// Recognizes `url` as media on a known host.
    fn media_url(&self, url: &str) -> Option<SourceControlMediaUrl>;
    /// Whether that host's driver is enabled and can fetch media.
    fn can_fetch_media<'a>(&'a self, provider_kind: &'a str) -> BoxFuture<'a, bool>;
}

/// Maps a drive path written for the other side of a Windows host to this host's form.
pub trait HostDrivePaths: Send + Sync {
    fn to_host_drive_path<'a>(&'a self, requested_path: &'a str) -> BoxFuture<'a, String>;
}
