//! Opening files for serving without following a path that changed underneath the check.
//!
//! A signed URL names a canonical path. Between validating that path and
//! reading it, the file can be replaced by a symlink, a FIFO, or another file.
//! [`open_media_file`] therefore keeps the descriptor it validated: every later
//! read goes through that descriptor, never through the path again.

use std::fs::{File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Bytes read per chunk when streaming a range.
pub const MEDIA_STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum MediaFileError {
    #[error("Failed to open media file '{path}'.")]
    Open {
        path: String,
        #[source]
        cause: io::Error,
    },
    #[error("Failed to read media file '{path}'.")]
    Read {
        path: String,
        #[source]
        cause: io::Error,
    },
    #[error("Failed to read metadata for media file '{path}'.")]
    Stat {
        path: String,
        #[source]
        cause: io::Error,
    },
}

/// Which file a path named when a URL was signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFileIdentity {
    pub device: String,
    pub inode: String,
}

/// What a file looked like at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaFileInfo {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    is_file: bool,
}

impl MediaFileInfo {
    #[cfg(unix)]
    pub(crate) fn from_metadata(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            mtime_ns: i128::from(metadata.mtime()) * 1_000_000_000
                + i128::from(metadata.mtime_nsec()),
            ctime_ns: i128::from(metadata.ctime()) * 1_000_000_000
                + i128::from(metadata.ctime_nsec()),
            is_file: metadata.file_type().is_file(),
        }
    }

    /// Without stable file identifiers, creation time stands in for the inode: a replaced file
    /// has a new one.
    #[cfg(not(unix))]
    pub(crate) fn from_metadata(metadata: &Metadata) -> Self {
        let nanos = |time: io::Result<std::time::SystemTime>| {
            time.ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_nanos() as i128)
        };
        let created = nanos(metadata.created());
        Self {
            device: 0,
            inode: (created as u64).max(1),
            size: metadata.len(),
            mtime_ns: nanos(metadata.modified()),
            ctime_ns: created,
            is_file: metadata.file_type().is_file(),
        }
    }

    pub fn is_file(&self) -> bool {
        self.is_file
    }

    pub fn identity(&self) -> MediaFileIdentity {
        MediaFileIdentity {
            device: self.device.to_string(),
            inode: self.inode.to_string(),
        }
    }

    fn same_file(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }

    fn matches(&self, identity: &MediaFileIdentity) -> bool {
        self.device.to_string() == identity.device && self.inode.to_string() == identity.inode
    }

    /// Identity, size and nanosecond times, so it moves whenever the file is edited or replaced.
    pub fn revision(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.device, self.inode, self.size, self.mtime_ns, self.ctime_ns
        )
    }
}

/// A validated, open regular file. Closing happens when the last clone is dropped.
#[derive(Debug, Clone)]
pub struct OpenMediaFile {
    file: Arc<File>,
    pub info: MediaFileInfo,
}

fn open_no_follow(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // No-follow refuses a link swapped in after the check; non-blocking keeps a FIFO swapped
        // in from hanging the open forever.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

fn open_media_file_blocking(
    path: &Path,
    identity: Option<&MediaFileIdentity>,
) -> io::Result<Option<OpenMediaFile>> {
    let before = MediaFileInfo::from_metadata(&std::fs::symlink_metadata(path)?);
    if !before.is_file || before.inode == 0 {
        return Ok(None);
    }
    if identity.is_some_and(|identity| !before.matches(identity)) {
        return Ok(None);
    }
    let file = open_no_follow(path)?;
    let info = MediaFileInfo::from_metadata(&file.metadata()?);
    if !info.is_file || !info.same_file(&before) {
        return Ok(None);
    }
    if identity.is_some_and(|identity| !info.matches(identity)) {
        return Ok(None);
    }
    // A parent directory replaced by a link changes where the path leads without changing the
    // file's own entry.
    if std::fs::canonicalize(path)? != path {
        return Ok(None);
    }
    let after = MediaFileInfo::from_metadata(&std::fs::symlink_metadata(path)?);
    if !after.is_file || !info.same_file(&after) {
        return Ok(None);
    }
    Ok(Some(OpenMediaFile {
        file: Arc::new(file),
        info,
    }))
}

/// Opens the regular file at a canonical path, or `None` when the path does not lead, without
/// links, to a regular file (and to the one `identity` names, when given).
pub async fn open_media_file(
    path: &Path,
    identity: Option<MediaFileIdentity>,
) -> Result<Option<OpenMediaFile>, MediaFileError> {
    let owned = path.to_path_buf();
    let opened =
        tokio::task::spawn_blocking(move || open_media_file_blocking(&owned, identity.as_ref()))
            .await
            .unwrap_or_else(|join| Err(io::Error::other(join)));
    opened.map_err(|cause| MediaFileError::Open {
        path: path.to_string_lossy().into_owned(),
        cause,
    })
}

/// The canonical form of a path; `None` when it cannot be resolved.
pub async fn real_path(path: &Path) -> Option<PathBuf> {
    tokio::fs::canonicalize(path).await.ok()
}

/// Follows links, as serving the path does. `None` when nothing can be read there.
pub async fn read_file_revision(path: &Path) -> Option<String> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    Some(MediaFileInfo::from_metadata(&metadata).revision())
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
}

/// Fills `buffer` from `offset`, stopping early only at end of file.
fn read_full_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match read_at(file, &mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

impl OpenMediaFile {
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&File) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let file = Arc::clone(&self.file);
        tokio::task::spawn_blocking(move || work(&file))
            .await
            .unwrap_or_else(|join| Err(io::Error::other(join)))
    }

    /// Up to `byte_count` bytes from the start of the file.
    pub async fn read_header(
        &self,
        path: &Path,
        byte_count: usize,
    ) -> Result<Vec<u8>, MediaFileError> {
        self.blocking(move |file| {
            let mut buffer = vec![0u8; byte_count];
            let read = read_full_at(file, &mut buffer, 0)?;
            buffer.truncate(read);
            Ok(buffer)
        })
        .await
        .map_err(|cause| MediaFileError::Read {
            path: path.to_string_lossy().into_owned(),
            cause,
        })
    }

    /// The descriptor's current metadata, which still describes the validated file.
    pub async fn stat(&self, path: &Path) -> Result<MediaFileInfo, MediaFileError> {
        self.blocking(|file| Ok(MediaFileInfo::from_metadata(&file.metadata()?)))
            .await
            .map_err(|cause| MediaFileError::Stat {
                path: path.to_string_lossy().into_owned(),
                cause,
            })
    }

    /// A reader over `bytes_to_read` bytes from `offset`; `None` for an empty or overflowing
    /// range.
    pub fn stream(&self, offset: u64, bytes_to_read: u64) -> Option<MediaFileRange> {
        if bytes_to_read == 0 {
            return None;
        }
        offset.checked_add(bytes_to_read)?;
        Some(MediaFileRange {
            file: self.clone(),
            offset,
            remaining: bytes_to_read,
        })
    }
}

/// A byte range of an open file, read one bounded chunk at a time so a large file is never held
/// in memory.
#[derive(Debug)]
pub struct MediaFileRange {
    file: OpenMediaFile,
    offset: u64,
    remaining: u64,
}

impl MediaFileRange {
    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    /// The next chunk, or `None` at the end of the range or of the file.
    pub async fn next_chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let length = self.remaining.min(MEDIA_STREAM_CHUNK_BYTES as u64) as usize;
        let offset = self.offset;
        let chunk = self
            .file
            .blocking(move |file| {
                let mut buffer = vec![0u8; length];
                let read = read_full_at(file, &mut buffer, offset)?;
                buffer.truncate(read);
                Ok(buffer)
            })
            .await?;
        if chunk.is_empty() {
            // The file shrank after it was measured.
            self.remaining = 0;
            return Ok(None);
        }
        self.offset += chunk.len() as u64;
        self.remaining -= chunk.len() as u64;
        Ok(Some(chunk))
    }

    /// The rest of the range in memory. Only for ranges already known to be small.
    pub async fn read_to_end(mut self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        (dir, root)
    }

    #[tokio::test]
    async fn opens_a_regular_file_and_reads_through_the_descriptor() {
        let (_dir, root) = canonical_dir();
        let path = root.join("a.bin");
        std::fs::write(&path, b"0123456789").unwrap();

        let file = open_media_file(&path, None).await.unwrap().unwrap();
        assert_eq!(file.info.size, 10);
        assert_eq!(file.read_header(&path, 4).await.unwrap(), b"0123");
        assert_eq!(file.read_header(&path, 64).await.unwrap(), b"0123456789");
        assert_eq!(
            file.stream(2, 5).unwrap().read_to_end().await.unwrap(),
            b"23456"
        );
        assert_eq!(
            file.stream(8, 50).unwrap().read_to_end().await.unwrap(),
            b"89"
        );
        assert!(file.stream(0, 0).is_none());
        assert!(file.stream(u64::MAX, 2).is_none());

        // Replacing the path does not change what the open descriptor serves.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replaced!!").unwrap();
        assert_eq!(file.read_header(&path, 4).await.unwrap(), b"0123");
    }

    #[tokio::test]
    async fn streams_in_bounded_chunks() {
        let (_dir, root) = canonical_dir();
        let path = root.join("big.bin");
        let bytes: Vec<u8> = (0..MEDIA_STREAM_CHUNK_BYTES * 2 + 10)
            .map(|i| i as u8)
            .collect();
        std::fs::write(&path, &bytes).unwrap();
        let file = open_media_file(&path, None).await.unwrap().unwrap();
        let mut range = file.stream(1, bytes.len() as u64 - 1).unwrap();
        let mut sizes = Vec::new();
        let mut collected = Vec::new();
        while let Some(chunk) = range.next_chunk().await.unwrap() {
            sizes.push(chunk.len());
            collected.extend(chunk);
        }
        assert_eq!(
            sizes,
            vec![MEDIA_STREAM_CHUNK_BYTES, MEDIA_STREAM_CHUNK_BYTES, 9]
        );
        assert_eq!(collected, &bytes[1..]);
    }

    #[tokio::test]
    async fn rejects_directories_and_missing_files() {
        let (_dir, root) = canonical_dir();
        assert!(open_media_file(&root, None).await.unwrap().is_none());
        assert!(matches!(
            open_media_file(&root.join("missing"), None).await,
            Err(MediaFileError::Open { .. })
        ));
    }

    #[tokio::test]
    async fn rejects_a_file_other_than_the_claimed_one() {
        let (_dir, root) = canonical_dir();
        let path = root.join("a.bin");
        std::fs::write(&path, b"one").unwrap();
        let identity = open_media_file(&path, None)
            .await
            .unwrap()
            .unwrap()
            .info
            .identity();
        assert!(open_media_file(&path, Some(identity.clone()))
            .await
            .unwrap()
            .is_some());

        let wrong = MediaFileIdentity {
            device: identity.device.clone(),
            inode: "1".into(),
        };
        assert!(open_media_file(&path, Some(wrong)).await.unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_links_and_non_canonical_paths() {
        let (_dir, root) = canonical_dir();
        let target = root.join("target.bin");
        std::fs::write(&target, b"secret").unwrap();
        let link = root.join("link.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_media_file(&link, None).await.unwrap().is_none());

        // A linked parent directory leads to a real file by a path that is not canonical.
        let real_dir = root.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("f.bin"), b"x").unwrap();
        std::os::unix::fs::symlink(&real_dir, root.join("alias")).unwrap();
        assert!(open_media_file(&root.join("alias/f.bin"), None)
            .await
            .unwrap()
            .is_none());
        assert!(open_media_file(&real_dir.join("f.bin"), None)
            .await
            .unwrap()
            .is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_a_fifo_without_blocking() {
        let (_dir, root) = canonical_dir();
        let fifo = root.join("pipe");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_media_file(&fifo, None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn revisions_move_with_the_file() {
        let (_dir, root) = canonical_dir();
        let path = root.join("a.txt");
        assert_eq!(read_file_revision(&path).await, None);
        std::fs::write(&path, b"one").unwrap();
        let first = read_file_revision(&path).await.unwrap();
        assert_eq!(read_file_revision(&path).await.unwrap(), first);
        std::fs::write(&path, b"longer").unwrap();
        assert_ne!(read_file_revision(&path).await.unwrap(), first);

        let file = open_media_file(&path, None).await.unwrap().unwrap();
        assert_eq!(
            file.info.revision(),
            read_file_revision(&path).await.unwrap()
        );
        assert_eq!(file.stat(&path).await.unwrap(), file.info);
    }
}
