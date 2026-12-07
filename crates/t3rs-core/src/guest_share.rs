//! Pure guest-share bookkeeping. Port of the store-free helpers of upstream
//! `GuestShareDecider`; the guest-share commands themselves are not decided here yet.

use std::collections::HashSet;

use t3rs_contracts::{ChatAttachment, ThreadGuestMessageStatus, ThreadGuestShare};

fn attachment_id(attachment: &ChatAttachment) -> &str {
    match attachment {
        ChatAttachment::ChatImageAttachment(attachment) => &attachment.id,
        ChatAttachment::ChatFileAttachment(attachment) => &attachment.id,
        ChatAttachment::ChatUnknownAttachment(attachment) => &attachment.id,
    }
}

/// Stored files a share change leaves behind: those of waiting messages that
/// were dismissed or dropped with the share. A sent message keeps its files,
/// which its thread message now holds.
pub fn released_guest_attachment_ids(
    before: Option<&ThreadGuestShare>,
    after: Option<&ThreadGuestShare>,
) -> Vec<String> {
    let Some(before) = before else {
        return Vec::new();
    };
    let kept: HashSet<&str> = after
        .filter(|after| after.id == before.id)
        .into_iter()
        .flat_map(|after| &after.messages)
        .filter(|message| message.status != ThreadGuestMessageStatus::Dismissed)
        .flat_map(|message| message.attachments.iter().flatten())
        .map(attachment_id)
        .collect();
    before
        .messages
        .iter()
        .filter(|message| message.status == ThreadGuestMessageStatus::Pending)
        .flat_map(|message| message.attachments.iter().flatten())
        .map(attachment_id)
        .filter(|id| !kept.contains(id))
        .map(str::to_owned)
        .collect()
}
