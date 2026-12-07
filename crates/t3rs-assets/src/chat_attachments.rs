//! Storing image attachments sent inline as data URLs.

use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use t3rs_contracts::{
    ChatAttachment, ChatImageAttachment, PersistChatAttachmentsError, UploadChatAttachment,
    UploadChatImageAttachment,
};

use crate::attachment_paths::resolve_attachment_relative_path;
use crate::attachment_store::{
    attachment_relative_path, chat_attachment_stable_key, create_deterministic_attachment_id,
};
use crate::image_mime::parse_base64_data_url;

fn persist_error(message: String, cause: Option<String>) -> PersistChatAttachmentsError {
    PersistChatAttachmentsError {
        tag: Default::default(),
        message,
        cause: cause.map(serde_json::Value::String),
    }
}

/// Writes each inline image under an identifier derived from its thread, message, position and
/// bytes, so a retried send reuses the stored file and changed bytes get a new identifier.
pub async fn persist_chat_attachments(
    attachments_dir: &Path,
    thread_id: &str,
    message_id: &str,
    attachments: &[UploadChatAttachment],
) -> Result<Vec<ChatAttachment>, PersistChatAttachmentsError> {
    let mut persisted = Vec::with_capacity(attachments.len());
    for (index, attachment) in attachments.iter().enumerate() {
        let UploadChatAttachment::UploadChatImageAttachment(attachment) = attachment;
        persisted.push(
            persist_chat_attachment(attachments_dir, thread_id, message_id, index, attachment)
                .await?,
        );
    }
    Ok(persisted)
}

async fn persist_chat_attachment(
    attachments_dir: &Path,
    thread_id: &str,
    message_id: &str,
    index: usize,
    attachment: &UploadChatImageAttachment,
) -> Result<ChatAttachment, PersistChatAttachmentsError> {
    let name = &attachment.name;
    let parsed = parse_base64_data_url(&attachment.data_url)
        .filter(|parsed| parsed.mime_type == attachment.mime_type.to_lowercase())
        .ok_or_else(|| {
            persist_error(
                format!("Attachment {name} has an invalid image payload."),
                None,
            )
        })?;
    let compact: String = parsed
        .base64
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .collect();
    let bytes = STANDARD.decode(compact).map_err(|cause| {
        persist_error(
            format!("Attachment {name} is not valid base64."),
            Some(cause.to_string()),
        )
    })?;
    if bytes.len() as u64 != attachment.size_bytes {
        return Err(persist_error(
            format!("Attachment {name} size does not match its payload."),
            None,
        ));
    }
    let id = create_deterministic_attachment_id(
        thread_id,
        &chat_attachment_stable_key(message_id, index, &bytes),
    )
    .ok_or_else(|| {
        persist_error(
            "Could not allocate an attachment identifier.".to_owned(),
            None,
        )
    })?;
    let persisted = ChatAttachment::ChatImageAttachment(ChatImageAttachment {
        r#type: Default::default(),
        id,
        name: name.clone(),
        mime_type: attachment.mime_type.clone(),
        size_bytes: attachment.size_bytes,
        source: None,
    });
    let write_error =
        |cause: String| persist_error(format!("Could not persist attachment {name}."), Some(cause));
    let path = attachment_relative_path(&persisted)
        .and_then(|relative| resolve_attachment_relative_path(attachments_dir, &relative))
        .ok_or_else(|| write_error("attachment path escapes the attachments directory".into()))?;
    tokio::fs::write(&path, &bytes)
        .await
        .map_err(|cause| write_error(cause.to_string()))?;
    Ok(persisted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upload(
        name: &str,
        mime_type: &str,
        size_bytes: u64,
        data_url: &str,
    ) -> UploadChatAttachment {
        UploadChatAttachment::UploadChatImageAttachment(UploadChatImageAttachment {
            id: None,
            r#type: Default::default(),
            name: name.to_owned(),
            mime_type: mime_type.to_owned(),
            size_bytes,
            data_url: data_url.to_owned(),
            source: None,
        })
    }

    #[tokio::test]
    async fn persists_images_under_stable_ids() {
        let dir = tempfile::tempdir().unwrap();
        let attachment = upload("a.png", "image/PNG", 5, "data:image/png;base64,aGVsbG8=");
        let first =
            persist_chat_attachments(dir.path(), "Thread 1", "msg-1", &[attachment.clone()])
                .await
                .unwrap();
        let ChatAttachment::ChatImageAttachment(image) = &first[0] else {
            panic!("expected an image");
        };
        assert!(image.id.starts_with("thread-1-"));
        assert_eq!(image.mime_type, "image/PNG");
        assert_eq!(
            std::fs::read(dir.path().join(format!("{}.png", image.id))).unwrap(),
            b"hello"
        );

        let again = persist_chat_attachments(dir.path(), "Thread 1", "msg-1", &[attachment])
            .await
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // Different bytes in the same slot get a different identifier.
        let changed = upload("a.png", "image/png", 5, "data:image/png;base64,SEVMTE8=");
        let other = persist_chat_attachments(dir.path(), "Thread 1", "msg-1", &[changed])
            .await
            .unwrap();
        assert_ne!(other, first);
    }

    #[tokio::test]
    async fn rejects_mismatched_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (
                upload("a.png", "image/png", 5, "data:image/jpeg;base64,aGVsbG8="),
                "Attachment a.png has an invalid image payload.",
            ),
            (
                upload("a.png", "image/png", 5, "not a data url"),
                "Attachment a.png has an invalid image payload.",
            ),
            (
                upload("a.png", "image/png", 4, "data:image/png;base64,aGVsbG8="),
                "Attachment a.png size does not match its payload.",
            ),
        ];
        for (attachment, message) in cases {
            let error = persist_chat_attachments(dir.path(), "t", "m", &[attachment])
                .await
                .unwrap_err();
            assert_eq!(error.message, message);
        }
        let error = persist_chat_attachments(
            dir.path(),
            "///",
            "m",
            &[upload(
                "a.png",
                "image/png",
                5,
                "data:image/png;base64,aGVsbG8=",
            )],
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "Could not allocate an attachment identifier."
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
