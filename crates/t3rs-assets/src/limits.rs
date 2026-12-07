//! Per-message attachment limits every provider turn is held to.

use t3rs_contracts::ChatAttachment;

use crate::image_mime::is_provider_send_turn_supported_image_mime_type;

pub const PROVIDER_SEND_TURN_MAX_ATTACHMENTS: usize = 100;
pub const PROVIDER_SEND_TURN_MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const PROVIDER_SEND_TURN_MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub const PROVIDER_SEND_TURN_MAX_TOTAL_IMAGE_BYTES: u64 = 80 * 1024 * 1024;

/// The fields of an attachment the limits read.
#[derive(Debug, Clone, Copy)]
pub struct AttachmentLimitInput<'a> {
    pub is_image: bool,
    pub mime_type: &'a str,
    pub size_bytes: u64,
}

impl<'a> From<&'a ChatAttachment> for AttachmentLimitInput<'a> {
    fn from(attachment: &'a ChatAttachment) -> Self {
        match attachment {
            ChatAttachment::ChatImageAttachment(image) => Self {
                is_image: true,
                mime_type: &image.mime_type,
                size_bytes: image.size_bytes,
            },
            ChatAttachment::ChatFileAttachment(file) => Self {
                is_image: false,
                mime_type: &file.mime_type,
                size_bytes: file.size_bytes,
            },
            ChatAttachment::ChatUnknownAttachment(unknown) => Self {
                is_image: unknown.r#type == "image",
                mime_type: &unknown.mime_type,
                size_bytes: unknown.size_bytes,
            },
        }
    }
}

/// The user-facing reason a set of attachments cannot be sent, if any.
pub fn provider_attachment_limit_error<'a>(
    attachments: impl IntoIterator<Item = AttachmentLimitInput<'a>>,
) -> Option<String> {
    let mut count = 0usize;
    let mut image_bytes = 0u64;
    for attachment in attachments {
        count += 1;
        if attachment.is_image
            || is_provider_send_turn_supported_image_mime_type(attachment.mime_type)
        {
            image_bytes = image_bytes.saturating_add(attachment.size_bytes);
        }
    }
    if count > PROVIDER_SEND_TURN_MAX_ATTACHMENTS {
        return Some(format!(
            "You can attach up to {PROVIDER_SEND_TURN_MAX_ATTACHMENTS} files per message or question response."
        ));
    }
    if image_bytes > PROVIDER_SEND_TURN_MAX_TOTAL_IMAGE_BYTES {
        return Some(
            "Images can total up to 80 MiB per message or question response. Use smaller images or send fewer at once."
                .to_owned(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(is_image: bool, mime_type: &str, size_bytes: u64) -> AttachmentLimitInput<'_> {
        AttachmentLimitInput {
            is_image,
            mime_type,
            size_bytes,
        }
    }

    #[test]
    fn allows_attachments_within_limits() {
        assert_eq!(
            provider_attachment_limit_error(vec![input(true, "image/png", 1024); 100]),
            None
        );
    }

    #[test]
    fn rejects_too_many_attachments() {
        assert_eq!(
            provider_attachment_limit_error(vec![input(false, "text/plain", 1); 101]).as_deref(),
            Some("You can attach up to 100 files per message or question response.")
        );
    }

    #[test]
    fn totals_images_including_image_typed_files() {
        let eight = vec![input(true, "image/png", PROVIDER_SEND_TURN_MAX_IMAGE_BYTES); 8];
        assert_eq!(provider_attachment_limit_error(eight.clone()), None);

        let mut over = eight;
        over.push(input(false, "IMAGE/WEBP", 1));
        assert!(provider_attachment_limit_error(over)
            .unwrap()
            .starts_with("Images can total up to 80 MiB"));

        // Non-image files do not count toward the image total.
        let files = vec![input(false, "application/pdf", PROVIDER_SEND_TURN_MAX_FILE_BYTES); 3];
        assert_eq!(provider_attachment_limit_error(files), None);
    }
}
