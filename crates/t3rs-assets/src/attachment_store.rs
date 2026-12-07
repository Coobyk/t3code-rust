//! Attachment identifiers and where their bytes are stored.
//!
//! An identifier is `<thread segment>-<uuid>[-<extension>]`. Image attachments
//! carry no extension suffix and are stored under an image extension inferred
//! from their type; generic files carry theirs in the identifier, so the
//! stored name is known without consulting the client again.

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use t3rs_contracts::ChatAttachment;
use uuid::Uuid;

use crate::attachment_paths::{
    normalize_attachment_relative_path, resolve_attachment_relative_path,
};
use crate::image_mime::{infer_image_extension, SAFE_IMAGE_FILE_EXTENSIONS};
use crate::path_util::extname;

pub const ATTACHMENT_ID_THREAD_SEGMENT_MAX_CHARS: usize = 80;
/// The thread segment of an upload no thread has claimed yet.
pub const PENDING_ATTACHMENT_THREAD_SEGMENT: &str = "pending";
const PENDING_ATTACHMENT_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
const PARTIAL_UPLOAD_MAX_AGE_MS: i64 = 60 * 60 * 1000;
const UUID_CHARS: usize = 36;

/// The parts of a well-formed attachment identifier, lowercased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAttachmentId {
    pub thread_segment: String,
    pub uuid: String,
    pub file_extension: Option<String>,
}

fn is_segment_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_thread_segment(segment: &str) -> bool {
    segment.split('-').all(is_segment_word)
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == UUID_CHARS
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn is_id_file_extension(value: &str) -> bool {
    (1..=10).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn split_segment_and_uuid(value: &str) -> Option<(&str, &str)> {
    let uuid_start = value.len().checked_sub(UUID_CHARS)?;
    if !value.is_char_boundary(uuid_start) {
        return None;
    }
    let uuid = &value[uuid_start..];
    let segment = value[..uuid_start].strip_suffix('-')?;
    (is_uuid(uuid) && is_thread_segment(segment)).then_some((segment, uuid))
}

/// Parses an identifier that names a single file: no path separators, no dots.
pub fn parse_attachment_id(attachment_id: &str) -> Option<ParsedAttachmentId> {
    let normalized = normalize_attachment_relative_path(attachment_id)?;
    if normalized.contains('/') || normalized.contains('.') {
        return None;
    }
    // A UUID's last group is 12 characters and an extension at most 10, so the two forms never
    // both match.
    if let Some((segment, uuid)) = split_segment_and_uuid(&normalized) {
        return Some(ParsedAttachmentId {
            thread_segment: segment.to_ascii_lowercase(),
            uuid: uuid.to_ascii_lowercase(),
            file_extension: None,
        });
    }
    let (head, extension) = normalized.rsplit_once('-')?;
    if !is_id_file_extension(extension) {
        return None;
    }
    let (segment, uuid) = split_segment_and_uuid(head)?;
    Some(ParsedAttachmentId {
        thread_segment: segment.to_ascii_lowercase(),
        uuid: uuid.to_ascii_lowercase(),
        file_extension: Some(extension.to_ascii_lowercase()),
    })
}

pub fn parse_attachment_uuid(attachment_id: &str) -> Option<String> {
    parse_attachment_id(attachment_id).map(|parsed| parsed.uuid)
}

pub fn parse_attachment_file_extension(attachment_id: &str) -> Option<String> {
    parse_attachment_id(attachment_id).and_then(|parsed| parsed.file_extension)
}

pub fn parse_thread_segment_from_attachment_id(attachment_id: &str) -> Option<String> {
    parse_attachment_id(attachment_id).map(|parsed| parsed.thread_segment)
}

pub fn is_pending_attachment_id(attachment_id: &str) -> bool {
    parse_thread_segment_from_attachment_id(attachment_id).as_deref()
        == Some(PENDING_ATTACHMENT_THREAD_SEGMENT)
}

/// The file-name-safe form of a thread id that prefixes its attachments.
pub fn to_safe_thread_attachment_segment(thread_id: &str) -> Option<String> {
    let mut segment = String::with_capacity(thread_id.len());
    for character in thread_id.trim().chars() {
        let lowered = character.to_ascii_lowercase();
        if lowered.is_ascii_lowercase() || lowered.is_ascii_digit() || lowered == '_' {
            segment.push(lowered);
        } else if !segment.ends_with('-') {
            // Runs of unsafe characters, and of hyphens, collapse to one hyphen.
            segment.push('-');
        }
    }
    let trimmed = segment.trim_matches(['-', '_']);
    let capped = &trimmed[..trimmed.len().min(ATTACHMENT_ID_THREAD_SEGMENT_MAX_CHARS)];
    let capped = capped.trim_end_matches(['-', '_']);
    if capped.is_empty() {
        return None;
    }
    // A thread really named "pending" must not collide with unclaimed uploads.
    Some(if capped == PENDING_ATTACHMENT_THREAD_SEGMENT {
        "_pending".to_owned()
    } else {
        capped.to_owned()
    })
}

/// The extension a generic file attachment is stored under.
pub fn attachment_file_extension(file_name: &str) -> String {
    let extension = extname(file_name).to_lowercase();
    let valid = extension.strip_prefix('.').is_some_and(|rest| {
        (1..=10).contains(&rest.len())
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    });
    // .part is reserved for pending uploads; the stale-upload sweep would delete stored files.
    if extension == ".part" || !valid {
        ".bin".to_owned()
    } else {
        extension
    }
}

fn attachment_id_extension_suffix(extension: Option<&str>) -> String {
    let Some(extension) = extension.filter(|value| !value.is_empty()) else {
        return String::new();
    };
    let normalized = extension
        .strip_prefix('.')
        .unwrap_or(extension)
        .to_lowercase();
    let valid = (1..=10).contains(&normalized.len())
        && normalized
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    if valid {
        format!("-{normalized}")
    } else {
        "-bin".to_owned()
    }
}

pub fn create_pending_attachment_id(extension: Option<&str>) -> String {
    format!(
        "{PENDING_ATTACHMENT_THREAD_SEGMENT}-{}{}",
        Uuid::new_v4(),
        attachment_id_extension_suffix(extension)
    )
}

pub fn create_attachment_id(thread_id: &str, extension: Option<&str>) -> Option<String> {
    let segment = to_safe_thread_attachment_segment(thread_id)?;
    Some(format!(
        "{segment}-{}{}",
        Uuid::new_v4(),
        attachment_id_extension_suffix(extension)
    ))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// An identifier that is the same for the same thread and key, so retries reuse the stored file.
pub fn create_deterministic_attachment_id(thread_id: &str, stable_key: &str) -> Option<String> {
    let segment = to_safe_thread_attachment_segment(thread_id)?;
    let seed = serde_json::to_string(&[thread_id, stable_key]).ok()?;
    let hash = sha256_hex(seed.as_bytes());
    Some(format!(
        "{segment}-{}-{}-{}-{}-{}",
        &hash[..8],
        &hash[8..12],
        &hash[12..16],
        &hash[16..20],
        &hash[20..32]
    ))
}

/// Retries keep ids; changed bytes must get new ids because clients cache images by id.
pub fn chat_attachment_stable_key(message_id: &str, index: usize, bytes: &[u8]) -> String {
    format!("{message_id}:{index}:{}", sha256_hex(bytes))
}

/// The identifiers among `attachment_ids` that belong to `thread_id`.
///
/// Only this thread's ids qualify, preserving source pages when deleting a fork.
pub fn thread_owned_attachment_ids<'a>(
    thread_id: &str,
    attachment_ids: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
    let Some(segment) = to_safe_thread_attachment_segment(thread_id) else {
        return Vec::new();
    };
    attachment_ids
        .into_iter()
        .filter(|id| parse_thread_segment_from_attachment_id(id).as_deref() == Some(&segment))
        .collect()
}

/// The stored file name of an attachment, or `None` for a kind this build cannot store.
pub fn attachment_relative_path(attachment: &ChatAttachment) -> Option<String> {
    match attachment {
        ChatAttachment::ChatImageAttachment(image) => Some(format!(
            "{}{}",
            image.id,
            infer_image_extension(&image.mime_type, Some(&image.name))
        )),
        ChatAttachment::ChatFileAttachment(file) => Some(format!(
            "{}{}",
            file.id,
            attachment_file_extension(&file.name)
        )),
        ChatAttachment::ChatUnknownAttachment(_) => None,
    }
}

pub fn resolve_attachment_path(
    attachments_dir: &Path,
    attachment: &ChatAttachment,
) -> Option<PathBuf> {
    resolve_attachment_relative_path(attachments_dir, &attachment_relative_path(attachment)?)
}

/// The existing stored file for an identifier.
pub fn resolve_attachment_path_by_id(
    attachments_dir: &Path,
    attachment_id: &str,
) -> Option<PathBuf> {
    let normalized = normalize_attachment_relative_path(attachment_id)?;
    if normalized.contains('/') || normalized.contains('.') {
        return None;
    }
    if let Some(extension) = parse_attachment_file_extension(&normalized) {
        let path = resolve_attachment_relative_path(
            attachments_dir,
            &format!("{normalized}.{extension}"),
        )?;
        return path.exists().then_some(path);
    }
    SAFE_IMAGE_FILE_EXTENSIONS
        .iter()
        .chain(&[".bin"])
        .filter_map(|extension| {
            resolve_attachment_relative_path(attachments_dir, &format!("{normalized}{extension}"))
        })
        .find(|path| path.exists())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentClaimPlan {
    pub final_id: String,
    pub current_path: PathBuf,
    pub final_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AttachmentClaimPlanError {
    #[error("invalid attachment id")]
    InvalidAttachmentId,
    #[error("invalid thread id")]
    InvalidThreadId,
    #[error("attachment must be a pending upload")]
    NotPending,
    #[error("attachment not found (removed or expired)")]
    NotFound,
    #[error("failed to create attachment id")]
    IdCreationFailed,
    #[error("failed to resolve attachment path")]
    PathResolutionFailed,
}

/// Plans moving a pending upload into `thread_id` under a fresh thread-scoped identifier.
pub fn plan_attachment_claim(
    attachments_dir: &Path,
    thread_id: &str,
    attachment_id: &str,
) -> Result<AttachmentClaimPlan, AttachmentClaimPlanError> {
    let parsed =
        parse_attachment_id(attachment_id).ok_or(AttachmentClaimPlanError::InvalidAttachmentId)?;
    if to_safe_thread_attachment_segment(thread_id).is_none() {
        return Err(AttachmentClaimPlanError::InvalidThreadId);
    }
    if parsed.thread_segment != PENDING_ATTACHMENT_THREAD_SEGMENT {
        return Err(AttachmentClaimPlanError::NotPending);
    }
    let current_path = resolve_attachment_path_by_id(attachments_dir, attachment_id)
        .ok_or(AttachmentClaimPlanError::NotFound)?;
    let final_id = create_attachment_id(thread_id, parsed.file_extension.as_deref())
        .ok_or(AttachmentClaimPlanError::IdCreationFailed)?;
    let current_name = current_path.to_string_lossy();
    let final_path = resolve_attachment_relative_path(
        attachments_dir,
        &format!("{final_id}{}", extname(&current_name)),
    )
    .ok_or(AttachmentClaimPlanError::PathResolutionFailed)?;
    Ok(AttachmentClaimPlan {
        final_id,
        current_path,
        final_path,
    })
}

fn parse_attachment_id_from_relative_path(relative_path: &str) -> Option<String> {
    let normalized = normalize_attachment_relative_path(relative_path)?;
    if normalized.contains('/') {
        return None;
    }
    let extension_index = normalized.rfind('.').filter(|index| *index > 0)?;
    let id = &normalized[..extension_index];
    (!id.contains('.')).then(|| id.to_owned())
}

fn modified_ms(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(elapsed.as_millis()).ok()
}

/// Deletes unclaimed uploads older than a day and abandoned partial uploads older than an hour.
///
/// Returns how many files were removed. Files of claimed attachments are never touched.
pub fn sweep_stale_pending_attachments(attachments_dir: &Path, now_ms: i64) -> usize {
    let Ok(entries) = fs::read_dir(attachments_dir) else {
        return 0;
    };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let is_partial = name.ends_with(".part");
        if !is_partial {
            // `<stored name>.txt` is the extracted-text sidecar of the upload beside it.
            let stored_name = match name.strip_suffix(".txt") {
                Some(stem) if stem.contains('.') => stem,
                _ => &name,
            };
            let pending = parse_attachment_id_from_relative_path(stored_name)
                .is_some_and(|id| is_pending_attachment_id(&id));
            if !pending {
                continue;
            }
        }
        let Some(resolved) = resolve_attachment_relative_path(attachments_dir, &name) else {
            continue;
        };
        let max_age_ms = if is_partial {
            PARTIAL_UPLOAD_MAX_AGE_MS
        } else {
            PENDING_ATTACHMENT_MAX_AGE_MS
        };
        let Some(modified_at) = modified_ms(&resolved) else {
            continue;
        };
        if now_ms - modified_at > max_age_ms && fs::remove_file(&resolved).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3rs_contracts::{ChatFileAttachment, ChatImageAttachment};

    const UUID: &str = "123e4567-e89b-12d3-a456-426614174000";

    fn image(id: &str, name: &str, mime_type: &str) -> ChatAttachment {
        ChatAttachment::ChatImageAttachment(ChatImageAttachment {
            r#type: Default::default(),
            id: id.to_owned(),
            name: name.to_owned(),
            mime_type: mime_type.to_owned(),
            size_bytes: 1,
            source: None,
        })
    }

    fn file(id: &str, name: &str) -> ChatAttachment {
        ChatAttachment::ChatFileAttachment(ChatFileAttachment {
            r#type: Default::default(),
            id: id.to_owned(),
            name: name.to_owned(),
            mime_type: "application/octet-stream".to_owned(),
            size_bytes: 1,
            source: None,
        })
    }

    #[test]
    fn sanitizes_thread_ids() {
        assert_eq!(
            to_safe_thread_attachment_segment("  Thread ABC/123  ").as_deref(),
            Some("thread-abc-123")
        );
        assert_eq!(
            to_safe_thread_attachment_segment("--a__--b--").as_deref(),
            Some("a__-b")
        );
        assert_eq!(to_safe_thread_attachment_segment("!!!"), None);
        assert_eq!(
            to_safe_thread_attachment_segment("Pending").as_deref(),
            Some("_pending")
        );
        let long = format!("{}-{}", "a".repeat(79), "b".repeat(10));
        assert_eq!(
            to_safe_thread_attachment_segment(&long).unwrap(),
            "a".repeat(79)
        );
    }

    #[test]
    fn parses_attachment_ids() {
        let parsed = parse_attachment_id(&format!("Thread-1-{}", UUID.to_uppercase())).unwrap();
        assert_eq!(parsed.thread_segment, "thread-1");
        assert_eq!(parsed.uuid, UUID);
        assert_eq!(parsed.file_extension, None);

        let parsed = parse_attachment_id(&format!("pending-{UUID}-PDF")).unwrap();
        assert_eq!(parsed.thread_segment, "pending");
        assert_eq!(parsed.file_extension.as_deref(), Some("pdf"));

        for bad in [
            UUID.to_owned(),
            format!("-{UUID}"),
            format!("a--b-{UUID}"),
            format!("a-{UUID}.png"),
            format!("dir/a-{UUID}"),
            format!("../a-{UUID}"),
            format!("a-{UUID}-"),
            format!("a-{UUID}-toolongextension"),
            format!("a-{}", &UUID[1..]),
            format!("é-{UUID}"),
        ] {
            assert_eq!(parse_attachment_id(&bad), None, "{bad}");
        }
    }

    #[test]
    fn creates_parseable_ids() {
        let pending = create_pending_attachment_id(Some(".PDF"));
        assert!(is_pending_attachment_id(&pending));
        assert_eq!(
            parse_attachment_file_extension(&pending).as_deref(),
            Some("pdf")
        );
        assert_eq!(
            parse_attachment_file_extension(&create_pending_attachment_id(None)),
            None
        );
        assert!(create_pending_attachment_id(Some(".tar.gz")).ends_with("-bin"));

        let id = create_attachment_id("Thread 1", Some("txt")).unwrap();
        assert_eq!(
            parse_thread_segment_from_attachment_id(&id).as_deref(),
            Some("thread-1")
        );
        assert!(!is_pending_attachment_id(
            &create_attachment_id("pending", None).unwrap()
        ));
        assert_eq!(create_attachment_id("///", None), None);
    }

    #[test]
    fn deterministic_ids_are_stable_and_content_addressed() {
        let key = chat_attachment_stable_key("msg-1", 0, b"bytes");
        assert_eq!(
            key,
            "msg-1:0:277089d91c0bdf4f2e6862ba7e4a07605119431f5d13f726dd352b06f1b206a9"
        );
        let first = create_deterministic_attachment_id("thread-1", &key).unwrap();
        assert_eq!(
            first,
            create_deterministic_attachment_id("thread-1", &key).unwrap()
        );
        assert!(parse_attachment_id(&first).is_some());
        assert_ne!(
            first,
            create_deterministic_attachment_id(
                "thread-1",
                &chat_attachment_stable_key("msg-1", 0, b"other")
            )
            .unwrap()
        );
        assert_ne!(
            first,
            create_deterministic_attachment_id("thread-2", &key).unwrap()
        );
    }

    #[test]
    fn file_extensions_are_safe() {
        assert_eq!(attachment_file_extension("Report.PDF"), ".pdf");
        assert_eq!(attachment_file_extension("upload.part"), ".bin");
        assert_eq!(attachment_file_extension("noext"), ".bin");
        assert_eq!(attachment_file_extension("a.toolongextension"), ".bin");
        assert_eq!(attachment_file_extension("a.t-x"), ".bin");
        assert_eq!(attachment_file_extension(".env"), ".bin");
    }

    #[test]
    fn relative_paths_follow_the_attachment_kind() {
        let id = format!("thread-1-{UUID}");
        assert_eq!(
            attachment_relative_path(&image(&id, "a.png", "image/png")),
            Some(format!("{id}.png"))
        );
        assert_eq!(
            attachment_relative_path(&image(&id, "a.weird", "image/x-weird")),
            Some(format!("{id}.bin"))
        );
        assert_eq!(
            attachment_relative_path(&file(&format!("{id}-pdf"), "a.pdf")),
            Some(format!("{id}-pdf.pdf"))
        );
    }

    #[test]
    fn resolves_existing_files_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let image_id = format!("thread-1-{UUID}");
        let file_id = format!("thread-1-{UUID}-pdf");
        assert_eq!(resolve_attachment_path_by_id(dir.path(), &image_id), None);
        fs::write(dir.path().join(format!("{image_id}.webp")), b"x").unwrap();
        fs::write(dir.path().join(format!("{file_id}.pdf")), b"x").unwrap();
        assert_eq!(
            resolve_attachment_path_by_id(dir.path(), &image_id),
            Some(dir.path().join(format!("{image_id}.webp")))
        );
        assert_eq!(
            resolve_attachment_path_by_id(dir.path(), &file_id),
            Some(dir.path().join(format!("{file_id}.pdf")))
        );
        assert_eq!(
            resolve_attachment_path_by_id(dir.path(), &format!("{image_id}.webp")),
            None
        );
        assert_eq!(
            resolve_attachment_path_by_id(dir.path(), "../etc/passwd"),
            None
        );
    }

    #[test]
    fn plans_claims_only_for_pending_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let pending = format!("pending-{UUID}-pdf");
        assert_eq!(
            plan_attachment_claim(dir.path(), "thread-1", &pending),
            Err(AttachmentClaimPlanError::NotFound)
        );
        fs::write(dir.path().join(format!("{pending}.pdf")), b"x").unwrap();

        let plan = plan_attachment_claim(dir.path(), "Thread 1", &pending).unwrap();
        assert_eq!(plan.current_path, dir.path().join(format!("{pending}.pdf")));
        assert!(plan.final_id.starts_with("thread-1-"));
        assert!(plan.final_id.ends_with("-pdf"));
        assert_ne!(parse_attachment_uuid(&plan.final_id).unwrap(), UUID);
        assert_eq!(
            plan.final_path,
            dir.path().join(format!("{}.pdf", plan.final_id))
        );

        assert_eq!(
            plan_attachment_claim(dir.path(), "thread-1", "nope"),
            Err(AttachmentClaimPlanError::InvalidAttachmentId)
        );
        assert_eq!(
            plan_attachment_claim(dir.path(), "!!!", &pending),
            Err(AttachmentClaimPlanError::InvalidThreadId)
        );
        assert_eq!(
            plan_attachment_claim(dir.path(), "thread-1", &format!("thread-2-{UUID}")),
            Err(AttachmentClaimPlanError::NotPending)
        );
    }

    #[test]
    fn filters_ids_to_the_owning_thread() {
        let own = format!("thread-1-{UUID}");
        let other = format!("thread-2-{UUID}");
        assert_eq!(
            thread_owned_attachment_ids("Thread 1", [own.as_str(), other.as_str(), "junk"]),
            vec![own.as_str()]
        );
    }

    #[test]
    fn sweeps_only_stale_pending_and_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let pending = format!("pending-{UUID}");
        let claimed = format!("thread-1-{UUID}");
        let names = [
            format!("{pending}.png"),
            format!("{pending}-docx.docx"),
            format!("{pending}-docx.docx.txt"),
            format!("{pending}.png.abc.part"),
            format!("{claimed}.png"),
            format!("{claimed}-txt.txt"),
            "unrelated.txt".to_owned(),
        ];
        for name in &names {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        let written_at = modified_ms(&dir.path().join(&names[0])).unwrap();
        let remaining = |dir: &Path| {
            let mut left: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort();
            left
        };

        assert_eq!(
            sweep_stale_pending_attachments(dir.path(), written_at + 1000),
            0
        );
        // Past the partial window only.
        assert_eq!(
            sweep_stale_pending_attachments(
                dir.path(),
                written_at + PARTIAL_UPLOAD_MAX_AGE_MS + 5000
            ),
            1
        );
        assert!(!remaining(dir.path()).contains(&names[3]));
        assert_eq!(
            sweep_stale_pending_attachments(
                dir.path(),
                written_at + PENDING_ATTACHMENT_MAX_AGE_MS + 5000
            ),
            3
        );
        let mut expected = vec![names[4].clone(), names[5].clone(), names[6].clone()];
        expected.sort();
        assert_eq!(remaining(dir.path()), expected);
        assert_eq!(
            sweep_stale_pending_attachments(&dir.path().join("missing"), 0),
            0
        );
    }
}
