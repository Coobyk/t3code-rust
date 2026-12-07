//! Attachments, media, asset URLs, and preview captures.
//!
//! This crate owns everything between a client asking for a file and the
//! server being willing to hand its bytes over:
//!
//! * [`attachment_store`] / [`attachment_paths`] — attachment identifiers and
//!   where they live below the attachments directory.
//! * [`upload`] — signed upload URLs and immutable publication of uploads.
//! * [`attachment_claims`] — moving pending uploads into a thread.
//! * [`access`] — signed asset URLs: minting them and resolving them again.
//! * [`media_file`] — race-resistant opening of files named by a signed URL.
//! * [`preview_revisions`] — bounded tracking of what an HTML preview loaded.
//!
//! Everything that belongs to another crate (project favicon discovery, turn
//! items, source-control hosts, secrets) is reached through a trait in
//! [`services`], so the HTTP and RPC layers wire in the real implementations.

pub mod access;
pub mod attachment_claims;
pub mod attachment_paths;
pub mod attachment_store;
pub mod chat_attachments;
pub mod clock;
pub mod file_preview;
pub mod icns;
pub mod image_dimensions;
pub mod image_mime;
pub mod limits;
pub mod media_file;
pub mod native_app_icon;
pub mod path_util;
pub mod pending_upload_owners;
pub mod preview_revisions;
pub mod services;
pub mod signer;
pub mod source_control_media;
pub mod theme_background;
pub mod tool_output;
pub mod upload;
pub mod workspace_paths;

pub mod prelude {
    pub use t3rs_contracts::*;
}
