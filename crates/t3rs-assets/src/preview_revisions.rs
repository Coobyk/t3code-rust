//! Tells an unchanged HTML preview from an edited one.
//!
//! A page's revision covers the page and the files it has requested, and no
//! other file: an edit elsewhere, even next to it, leaves it alone.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::media_file::read_file_revision;

const MAX_TRACKED_DOCUMENTS: usize = 64;
pub const MAX_TRACKED_FILES_PER_DOCUMENT: usize = 256;
const REVISION_READ_CONCURRENCY: usize = 8;

/// One opened HTML page: the canonical workspace root and the page's path below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PreviewDocument {
    pub workspace_root: PathBuf,
    pub entry_relative_path: String,
}

#[derive(Default)]
struct DocumentFiles {
    version: u64,
    /// The page loads more files than are tracked, so no revision can speak for it.
    overflowed: bool,
    /// What each requested file looked like when last compared; `None` while it is missing.
    /// Kept in first-request order.
    files: Vec<(String, Option<String>)>,
}

struct DocumentState {
    /// Held across a batch of reads, so an older read never overwrites a newer one.
    files: AsyncMutex<DocumentFiles>,
    last_minted: AtomicU64,
}

#[derive(Default)]
struct Tracked {
    documents: HashMap<PreviewDocument, Arc<DocumentState>>,
    mints: u64,
}

pub struct WorkspacePreviewRevisions {
    /// Tracked files are forgotten on restart, so revisions from an earlier process must not
    /// match.
    process_id: String,
    tracked: Mutex<Tracked>,
    /// One counter for all documents, so a document tracked again never repeats a revision.
    versions: Mutex<u64>,
}

impl Default for WorkspacePreviewRevisions {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspacePreviewRevisions {
    pub fn new() -> Self {
        Self {
            process_id: Uuid::new_v4().to_string(),
            tracked: Mutex::new(Tracked::default()),
            versions: Mutex::new(0),
        }
    }

    fn next_version(&self) -> u64 {
        let mut versions = self
            .versions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *versions += 1;
        *versions
    }

    fn record(&self, state: &mut DocumentFiles, relative_path: &str, revision: Option<String>) {
        match state
            .files
            .iter_mut()
            .find(|(path, _)| path == relative_path)
        {
            None => {
                if state.files.len() >= MAX_TRACKED_FILES_PER_DOCUMENT {
                    state.overflowed = true;
                } else {
                    state.files.push((relative_path.to_owned(), revision));
                }
            }
            Some((_, known)) if *known == revision => {}
            Some((_, known)) => {
                *known = revision;
                state.version = self.next_version();
            }
        }
    }

    /// The page's current revision. `None` when the page cannot be tracked; the client then
    /// reloads on workspace changes.
    pub async fn revision(&self, document: &PreviewDocument) -> Option<String> {
        let state = {
            let mut tracked = self
                .tracked
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            tracked.mints += 1;
            let minted = tracked.mints;
            let state = match tracked.documents.get(document) {
                Some(existing) => Arc::clone(existing),
                None => {
                    let state = Arc::new(DocumentState {
                        files: AsyncMutex::new(DocumentFiles {
                            version: self.next_version(),
                            ..DocumentFiles::default()
                        }),
                        last_minted: AtomicU64::new(0),
                    });
                    tracked
                        .documents
                        .insert(document.clone(), Arc::clone(&state));
                    state
                }
            };
            state.last_minted.store(minted, Ordering::Relaxed);
            if tracked.documents.len() > MAX_TRACKED_DOCUMENTS {
                // The least recently minted document is dropped first.
                let oldest = tracked
                    .documents
                    .iter()
                    .min_by_key(|(_, state)| state.last_minted.load(Ordering::Relaxed))
                    .map(|(key, _)| key.clone());
                if let Some(oldest) = oldest {
                    tracked.documents.remove(&oldest);
                }
            }
            state
        };

        let mut files = state.files.lock().await;
        let mut relative_paths = vec![document.entry_relative_path.clone()];
        for (path, _) in &files.files {
            if *path != document.entry_relative_path {
                relative_paths.push(path.clone());
            }
        }
        for batch in relative_paths.chunks(REVISION_READ_CONCURRENCY) {
            let reads = batch.iter().map(|relative_path| {
                let path = document.workspace_root.join(relative_path);
                tokio::spawn(async move { read_file_revision(&path).await })
            });
            let handles: Vec<_> = reads.collect();
            for (relative_path, handle) in batch.iter().zip(handles) {
                let revision = handle.await.ok().flatten();
                self.record(&mut files, relative_path, revision);
            }
        }
        (!files.overflowed).then(|| format!("{}:{}", self.process_id, files.version))
    }

    /// Records a file the page requested, found or not, as part of the page.
    pub async fn observe(&self, document: &PreviewDocument, relative_path: &str) {
        // A document nobody minted here gets a new revision on its next mint, which reloads it.
        let state = {
            let tracked = self
                .tracked
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            tracked.documents.get(document).cloned()
        };
        let Some(state) = state else {
            return;
        };
        let mut files = state.files.lock().await;
        let revision = read_file_revision(&document.workspace_root.join(relative_path)).await;
        self.record(&mut files, relative_path, revision);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(dir: &tempfile::TempDir, entry: &str) -> PreviewDocument {
        PreviewDocument {
            workspace_root: dir.path().to_path_buf(),
            entry_relative_path: entry.to_owned(),
        }
    }

    fn write(dir: &tempfile::TempDir, name: &str, contents: &str) {
        std::fs::write(dir.path().join(name), contents).unwrap();
    }

    #[tokio::test]
    async fn revision_is_stable_until_the_page_changes() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "index.html", "<p>one</p>");
        let revisions = WorkspacePreviewRevisions::new();
        let page = document(&dir, "index.html");

        let first = revisions.revision(&page).await.unwrap();
        assert_eq!(revisions.revision(&page).await.unwrap(), first);

        write(&dir, "index.html", "<p>two, longer</p>");
        let second = revisions.revision(&page).await.unwrap();
        assert_ne!(second, first);
        assert_eq!(revisions.revision(&page).await.unwrap(), second);
    }

    #[tokio::test]
    async fn only_observed_files_are_part_of_the_page() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "index.html", "<p>page</p>");
        write(&dir, "style.css", "a{}");
        write(&dir, "unrelated.css", "b{}");
        let revisions = WorkspacePreviewRevisions::new();
        let page = document(&dir, "index.html");

        let first = revisions.revision(&page).await.unwrap();
        revisions.observe(&page, "style.css").await;
        // Starting to track a file is not a change.
        assert_eq!(revisions.revision(&page).await.unwrap(), first);

        write(&dir, "unrelated.css", "b{color:red}");
        assert_eq!(revisions.revision(&page).await.unwrap(), first);

        write(&dir, "style.css", "a{color:red}");
        let second = revisions.revision(&page).await.unwrap();
        assert_ne!(second, first);
    }

    #[tokio::test]
    async fn a_missing_file_appearing_or_vanishing_is_a_change() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "index.html", "<p>page</p>");
        let revisions = WorkspacePreviewRevisions::new();
        let page = document(&dir, "index.html");
        let first = revisions.revision(&page).await.unwrap();

        revisions.observe(&page, "late.js").await;
        assert_eq!(revisions.revision(&page).await.unwrap(), first);
        write(&dir, "late.js", "1");
        let second = revisions.revision(&page).await.unwrap();
        assert_ne!(second, first);
        std::fs::remove_file(dir.path().join("late.js")).unwrap();
        assert_ne!(revisions.revision(&page).await.unwrap(), second);
    }

    #[tokio::test]
    async fn observing_an_unminted_document_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "index.html", "<p>page</p>");
        let revisions = WorkspacePreviewRevisions::new();
        let page = document(&dir, "index.html");
        revisions.observe(&page, "style.css").await;
        assert!(revisions.tracked.lock().unwrap().documents.is_empty());
    }

    #[tokio::test]
    async fn too_many_files_make_the_page_untrackable() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "index.html", "<p>page</p>");
        let revisions = WorkspacePreviewRevisions::new();
        let page = document(&dir, "index.html");
        assert!(revisions.revision(&page).await.is_some());
        for index in 0..MAX_TRACKED_FILES_PER_DOCUMENT - 1 {
            revisions.observe(&page, &format!("f{index}.js")).await;
        }
        assert!(revisions.revision(&page).await.is_some());
        revisions.observe(&page, "one-too-many.js").await;
        assert_eq!(revisions.revision(&page).await, None);
    }

    #[tokio::test]
    async fn tracks_a_bounded_number_of_documents_and_never_repeats_a_revision() {
        let dir = tempfile::tempdir().unwrap();
        let revisions = WorkspacePreviewRevisions::new();
        write(&dir, "p0.html", "x");
        let first_page = document(&dir, "p0.html");
        let first = revisions.revision(&first_page).await.unwrap();

        for index in 1..=MAX_TRACKED_DOCUMENTS {
            let name = format!("p{index}.html");
            write(&dir, &name, "x");
            revisions.revision(&document(&dir, &name)).await.unwrap();
        }
        assert_eq!(
            revisions.tracked.lock().unwrap().documents.len(),
            MAX_TRACKED_DOCUMENTS
        );
        // The first page was evicted; tracked again, it gets a revision it never had.
        assert_ne!(revisions.revision(&first_page).await.unwrap(), first);
    }

    #[tokio::test]
    async fn reminting_keeps_a_document_from_being_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let revisions = WorkspacePreviewRevisions::new();
        write(&dir, "keep.html", "x");
        let keep = document(&dir, "keep.html");
        let first = revisions.revision(&keep).await.unwrap();
        for index in 0..MAX_TRACKED_DOCUMENTS - 1 {
            let name = format!("p{index}.html");
            write(&dir, &name, "x");
            revisions.revision(&document(&dir, &name)).await.unwrap();
        }
        assert_eq!(revisions.revision(&keep).await.unwrap(), first);
        write(&dir, "extra.html", "x");
        revisions
            .revision(&document(&dir, "extra.html"))
            .await
            .unwrap();
        assert_eq!(revisions.revision(&keep).await.unwrap(), first);
    }

    #[tokio::test]
    async fn revisions_from_another_process_do_not_match() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "index.html", "x");
        let page = document(&dir, "index.html");
        let one = WorkspacePreviewRevisions::new()
            .revision(&page)
            .await
            .unwrap();
        let two = WorkspacePreviewRevisions::new()
            .revision(&page)
            .await
            .unwrap();
        assert_ne!(one, two);
    }
}
