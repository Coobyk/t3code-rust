//! Wire/domain types shared by server and clients.
//!
//! [`generated`] mirrors the upstream `packages/contracts/src` schemas, one
//! module per upstream file, and is re-exported flat from the crate root.
//! [`support`] holds the hand-written building blocks the generated code uses.
//! `tools/gen-contracts.mjs` regenerates [`generated`] from an upstream
//! checkout; see its header for usage.
//!
//! # Wire conventions
//!
//! - JSON field names are the upstream names; Rust fields are `snake_case`.
//! - `string_enum!` types keep unknown strings in an `Unknown(String)` variant.
//! - `tagged_union!` types dispatch on the upstream discriminant. Unions that
//!   upstream declares forward compatible are `open` and keep an unknown member
//!   as [`UnknownMember`]; the others reject an unknown discriminant as upstream does.
//! - Optional keys are `Option<T>` and are omitted when `None`. `null` is
//!   accepted for them on decode. A nullable optional key that patches use to
//!   clear a value is `Option<Option<T>>`.
//! - Every websocket RPC is listed in [`WS_RPCS`], [`WsRpcMethod`] and as a
//!   typed marker in [`rpc::methods`].
//!
//! # Known gaps
//!
//! - Validation is structural. Upstream refinements other than trimmed
//!   non-blank identifiers (slug patterns, length and range limits, integer
//!   bounds beyond signedness) are not enforced on decode.
//! - Timestamps stay as the ISO strings they are on the wire ([`DateTimeUtc`]).
//! - The opt-in compact wire forms (`compactShell`, the `ids` table of
//!   `withRecordIdTable`) are not implemented; the affected snapshot types
//!   model the plain form only.
//! - Upstream helper functions and non-JSON constants are not ported; only
//!   schemas, string/number/boolean constants and plain JSON constants are.
//! - Unions without a discriminant are `#[serde(untagged)]` and pick the first
//!   member that decodes, which can differ from upstream for overlapping members.
//! - Non-finite numbers, which the upstream JSON codec writes as strings, do not decode.

pub mod generated;
pub mod support;

pub use generated::*;
pub use support::*;
