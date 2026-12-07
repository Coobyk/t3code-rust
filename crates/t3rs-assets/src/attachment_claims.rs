//! Moving pending uploads into the thread that sends them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use t3rs_contracts::ChatAttachment;

use crate::attachment_store::{
    parse_thread_segment_from_attachment_id, plan_attachment_claim, resolve_attachment_path,
    PENDING_ATTACHMENT_THREAD_SEGMENT,
};
use crate::image_mime::is_svg_attachment;
use crate::limits::provider_attachment_limit_error;
use crate::services::DocumentText;
use crate::upload::sidecar_path;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AttachmentClaimError {
    pub message: String,
    pub cause: Option<String>,
}

impl AttachmentClaimError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cause: None,
        }
    }

    fn caused(message: impl Into<String>, cause: impl ToString) -> Self {
        Self {
            message: message.into(),
            cause: Some(cause.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedAttachments {
    pub attachments: Vec<ChatAttachment>,
    /// Every file this claim created, for [`release_claimed_attachments`].
    pub claimed_paths: Vec<PathBuf>,
}

fn attachment_id(attachment: &ChatAttachment) -> &str {
    match attachment {
        ChatAttachment::ChatImageAttachment(image) => &image.id,
        ChatAttachment::ChatFileAttachment(file) => &file.id,
        ChatAttachment::ChatUnknownAttachment(unknown) => &unknown.id,
    }
}

fn attachment_name(attachment: &ChatAttachment) -> &str {
    match attachment {
        ChatAttachment::ChatImageAttachment(image) => &image.name,
        ChatAttachment::ChatFileAttachment(file) => &file.name,
        ChatAttachment::ChatUnknownAttachment(unknown) => &unknown.name,
    }
}

fn attachment_size(attachment: &ChatAttachment) -> u64 {
    match attachment {
        ChatAttachment::ChatImageAttachment(image) => image.size_bytes,
        ChatAttachment::ChatFileAttachment(file) => file.size_bytes,
        ChatAttachment::ChatUnknownAttachment(unknown) => unknown.size_bytes,
    }
}

pub fn validate_attachment_limits(
    attachments: &[ChatAttachment],
) -> Result<(), AttachmentClaimError> {
    match provider_attachment_limit_error(attachments.iter().map(Into::into)) {
        Some(message) => Err(AttachmentClaimError::new(message)),
        None => Ok(()),
    }
}

pub fn attachment_is_pending_upload(attachment: &ChatAttachment) -> bool {
    parse_thread_segment_from_attachment_id(attachment_id(attachment)).as_deref()
        == Some(PENDING_ATTACHMENT_THREAD_SEGMENT)
}

/// Remove partial claims only before dispatch, or after proving they were not accepted.
pub async fn release_claimed_attachments(claimed_paths: &[PathBuf]) {
    for path in claimed_paths {
        let _ = tokio::fs::remove_file(path).await;
        let _ = tokio::fs::remove_file(sidecar_path(path)).await;
    }
}

/// The attachment as the thread will store it: claimed identifier, lowercased type, and an
/// `.svg` suffix on SVG files that lack one.
fn normalized_attachment(attachment: &ChatAttachment, final_id: &str) -> ChatAttachment {
    let mut normalized = attachment.clone();
    match &mut normalized {
        ChatAttachment::ChatImageAttachment(image) => {
            image.id = final_id.to_owned();
            image.mime_type = image.mime_type.to_lowercase();
        }
        ChatAttachment::ChatFileAttachment(file) => {
            file.id = final_id.to_owned();
            if is_svg_attachment(&file.name, &file.mime_type)
                && !file.name.to_ascii_lowercase().ends_with(".svg")
            {
                file.name.push_str(".svg");
            }
            file.mime_type = file.mime_type.to_lowercase();
        }
        ChatAttachment::ChatUnknownAttachment(unknown) => {
            unknown.id = final_id.to_owned();
            unknown.mime_type = unknown.mime_type.to_lowercase();
        }
    }
    normalized
}

/// Copies each pending upload into `thread_id` under a thread-scoped identifier.
///
/// Copies preserve the pending retry source after a failed bootstrap; the pending sweep reclaims
/// it. On failure every file this call created is removed again.
pub async fn claim_pending_attachments(
    attachments_dir: &Path,
    documents: &dyn DocumentText,
    thread_id: &str,
    attachments: &[ChatAttachment],
) -> Result<ClaimedAttachments, AttachmentClaimError> {
    validate_attachment_limits(attachments)?;
    let unique: HashSet<&str> = attachments.iter().map(attachment_id).collect();
    if unique.len() != attachments.len() {
        return Err(AttachmentClaimError::new(
            "Duplicate attachment ids are not allowed.",
        ));
    }
    if !attachments.iter().any(attachment_is_pending_upload) {
        return Ok(ClaimedAttachments {
            attachments: attachments.to_vec(),
            claimed_paths: Vec::new(),
        });
    }
    let mut claimed_paths = Vec::new();
    let mut claimed = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        match claim_one(
            attachments_dir,
            documents,
            thread_id,
            attachment,
            &mut claimed_paths,
        )
        .await
        {
            Ok(attachment) => claimed.push(attachment),
            Err(error) => {
                release_claimed_attachments(&claimed_paths).await;
                return Err(error);
            }
        }
    }
    Ok(ClaimedAttachments {
        attachments: claimed,
        claimed_paths,
    })
}

async fn claim_one(
    attachments_dir: &Path,
    documents: &dyn DocumentText,
    thread_id: &str,
    attachment: &ChatAttachment,
    claimed_paths: &mut Vec<PathBuf>,
) -> Result<ChatAttachment, AttachmentClaimError> {
    if !attachment_is_pending_upload(attachment) {
        return Ok(attachment.clone());
    }
    let name = attachment_name(attachment);
    let claim = plan_attachment_claim(attachments_dir, thread_id, attachment_id(attachment))
        .map_err(|reason| {
            AttachmentClaimError::new(format!("Attachment '{name}' cannot be sent: {reason}."))
        })?;
    let info = tokio::fs::metadata(&claim.current_path)
        .await
        .map_err(|cause| {
            AttachmentClaimError::caused(
                format!("Attachment '{name}' cannot be sent: attachment not found."),
                cause,
            )
        })?;
    if info.len() != attachment_size(attachment) {
        return Err(AttachmentClaimError::new(format!(
            "Attachment '{name}' cannot be sent: stored size does not match."
        )));
    }
    let normalized = normalized_attachment(attachment, &claim.final_id);
    // An upload stored as one kind cannot be claimed as another: the stored extension decides
    // how the bytes are served.
    if resolve_attachment_path(attachments_dir, &normalized).as_ref() != Some(&claim.final_path) {
        return Err(AttachmentClaimError::new(format!(
            "Attachment '{name}' cannot be sent: attachment type does not match the upload."
        )));
    }
    // Registered before the copy so a cancelled or failed copy is still cleaned up.
    claimed_paths.push(claim.final_path.clone());
    tokio::fs::copy(&claim.current_path, &claim.final_path)
        .await
        .map_err(|cause| {
            AttachmentClaimError::caused(
                format!("Failed to claim attachment '{name}' for this thread."),
                cause,
            )
        })?;
    let sidecar = sidecar_path(&claim.current_path);
    if tokio::fs::try_exists(&sidecar).await.unwrap_or(false) {
        let final_sidecar = sidecar_path(&claim.final_path);
        if tokio::fs::copy(&sidecar, &final_sidecar).await.is_ok() {
            claimed_paths.push(final_sidecar);
        } else {
            // Extracted text is a convenience; a failed copy must not leave half of it behind.
            let _ = tokio::fs::remove_file(&final_sidecar).await;
        }
    } else if let Some(extracted) = documents.ensure(&claim.final_path).await {
        claimed_paths.push(extracted);
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::NoDocumentText;
    use crate::upload::test_support::RecordingDocuments;
    use t3rs_contracts::{ChatFileAttachment, ChatImageAttachment};

    const UUID: &str = "123e4567-e89b-12d3-a456-426614174000";
    const UUID_2: &str = "223e4567-e89b-12d3-a456-426614174000";

    fn image(id: &str, name: &str, size_bytes: u64) -> ChatAttachment {
        ChatAttachment::ChatImageAttachment(ChatImageAttachment {
            r#type: Default::default(),
            id: id.to_owned(),
            name: name.to_owned(),
            mime_type: "image/PNG".to_owned(),
            size_bytes,
            source: None,
        })
    }

    fn file(id: &str, name: &str, mime_type: &str, size_bytes: u64) -> ChatAttachment {
        ChatAttachment::ChatFileAttachment(ChatFileAttachment {
            r#type: Default::default(),
            id: id.to_owned(),
            name: name.to_owned(),
            mime_type: mime_type.to_owned(),
            size_bytes,
            source: None,
        })
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn claims_pending_uploads_by_copy() {
        let dir = tempfile::tempdir().unwrap();
        let pending = format!("pending-{UUID}");
        std::fs::write(dir.path().join(format!("{pending}.png")), b"hello").unwrap();
        let existing = image(&format!("thread-1-{UUID_2}"), "old.png", 3);

        let claimed = claim_pending_attachments(
            dir.path(),
            &NoDocumentText,
            "Thread 1",
            &[image(&pending, "shot.png", 5), existing.clone()],
        )
        .await
        .unwrap();

        let ChatAttachment::ChatImageAttachment(first) = &claimed.attachments[0] else {
            panic!("expected an image");
        };
        assert!(first.id.starts_with("thread-1-"));
        assert_eq!(first.mime_type, "image/png");
        assert_eq!(claimed.attachments[1], existing);
        let final_path = dir.path().join(format!("{}.png", first.id));
        assert_eq!(claimed.claimed_paths, vec![final_path.clone()]);
        assert_eq!(std::fs::read(&final_path).unwrap(), b"hello");
        // The pending source stays for a retry.
        assert!(dir.path().join(format!("{pending}.png")).exists());

        release_claimed_attachments(&claimed.claimed_paths).await;
        assert_eq!(names(dir.path()), vec![format!("{pending}.png")]);
    }

    #[tokio::test]
    async fn copies_or_extracts_document_text() {
        let dir = tempfile::tempdir().unwrap();
        let with_sidecar = format!("pending-{UUID}-docx");
        std::fs::write(dir.path().join(format!("{with_sidecar}.docx")), b"doc").unwrap();
        std::fs::write(dir.path().join(format!("{with_sidecar}.docx.txt")), b"text").unwrap();
        let without_sidecar = format!("pending-{UUID_2}-docx");
        std::fs::write(dir.path().join(format!("{without_sidecar}.docx")), b"doc").unwrap();

        let documents = RecordingDocuments::default();
        let claimed = claim_pending_attachments(
            dir.path(),
            &documents,
            "thread-1",
            &[
                file(&with_sidecar, "a.docx", "application/octet-stream", 3),
                file(&without_sidecar, "b.docx", "application/octet-stream", 3),
            ],
        )
        .await
        .unwrap();
        assert_eq!(claimed.claimed_paths.len(), 4);
        assert_eq!(std::fs::read(&claimed.claimed_paths[1]).unwrap(), b"text");
        assert_eq!(
            std::fs::read(&claimed.claimed_paths[3]).unwrap(),
            b"extracted"
        );
        // Only the upload that had no text was sent for extraction.
        assert_eq!(
            *documents.ensured.lock().unwrap(),
            vec![claimed.claimed_paths[2].clone()]
        );
    }

    #[tokio::test]
    async fn svg_files_gain_their_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let pending = format!("pending-{UUID}-svg");
        std::fs::write(dir.path().join(format!("{pending}.svg")), b"<svg/>").unwrap();
        let claimed = claim_pending_attachments(
            dir.path(),
            &NoDocumentText,
            "thread-1",
            &[file(&pending, "logo", "image/SVG+xml", 6)],
        )
        .await
        .unwrap();
        let ChatAttachment::ChatFileAttachment(file) = &claimed.attachments[0] else {
            panic!("expected a file");
        };
        assert_eq!(file.name, "logo.svg");
        assert_eq!(file.mime_type, "image/svg+xml");
    }

    #[tokio::test]
    async fn a_failed_claim_rolls_back_earlier_ones() {
        let dir = tempfile::tempdir().unwrap();
        let good = format!("pending-{UUID}");
        std::fs::write(dir.path().join(format!("{good}.png")), b"hello").unwrap();
        let missing = format!("pending-{UUID_2}");

        let error = claim_pending_attachments(
            dir.path(),
            &NoDocumentText,
            "thread-1",
            &[image(&good, "a.png", 5), image(&missing, "b.png", 5)],
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "Attachment 'b.png' cannot be sent: attachment not found (removed or expired)."
        );
        assert_eq!(names(dir.path()), vec![format!("{good}.png")]);
    }

    #[tokio::test]
    async fn rejects_size_type_and_duplicate_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        let pending = format!("pending-{UUID}");
        std::fs::write(dir.path().join(format!("{pending}.png")), b"hello").unwrap();

        let error = claim_pending_attachments(
            dir.path(),
            &NoDocumentText,
            "thread-1",
            &[image(&pending, "a.png", 4)],
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "Attachment 'a.png' cannot be sent: stored size does not match."
        );

        // Uploaded as an image, claimed as a file.
        let error = claim_pending_attachments(
            dir.path(),
            &NoDocumentText,
            "thread-1",
            &[file(&pending, "a.html", "text/html", 5)],
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "Attachment 'a.html' cannot be sent: attachment type does not match the upload."
        );

        let error = claim_pending_attachments(
            dir.path(),
            &NoDocumentText,
            "thread-1",
            &[image(&pending, "a.png", 5), image(&pending, "a.png", 5)],
        )
        .await
        .unwrap_err();
        assert_eq!(error.message, "Duplicate attachment ids are not allowed.");

        let error = claim_pending_attachments(
            dir.path(),
            &NoDocumentText,
            "!!!",
            &[image(&pending, "a.png", 5)],
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "Attachment 'a.png' cannot be sent: invalid thread id."
        );
        assert_eq!(names(dir.path()), vec![format!("{pending}.png")]);
    }

    #[tokio::test]
    async fn nothing_pending_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let attachments = vec![image(&format!("thread-1-{UUID}"), "a.png", 5)];
        let claimed =
            claim_pending_attachments(dir.path(), &NoDocumentText, "thread-1", &attachments)
                .await
                .unwrap();
        assert_eq!(claimed.attachments, attachments);
        assert!(claimed.claimed_paths.is_empty());
    }
}
