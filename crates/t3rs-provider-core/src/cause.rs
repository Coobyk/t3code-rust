//! Structural error causes.
//!
//! Upstream errors are tagged objects linked by `cause`. Failure classification
//! ([`crate::failure`]) reads only the tag and a few fixed fields of each link, never
//! free-form text, so the chain is kept as plain data that any adapter crate can build.

use std::fmt;
use std::sync::Arc;

use serde_json::{Map, Value};

/// One link of an error chain: an optional tag, an optional message, named fields,
/// and the link it wraps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ErrorCause {
    tag: Option<String>,
    message: Option<String>,
    fields: Map<String, Value>,
    cause: Option<Arc<ErrorCause>>,
}

impl ErrorCause {
    /// A link carrying the `_tag` of a domain error.
    pub fn tagged(tag: impl Into<String>) -> Self {
        Self {
            tag: Some(tag.into()),
            ..Self::default()
        }
    }

    /// An untagged link, such as a foreign error. Its text is never shown to users.
    pub fn opaque(message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            ..Self::default()
        }
    }

    /// Captures a `std::error::Error` and its `source` chain as untagged links.
    pub fn from_error(error: &(dyn std::error::Error + 'static)) -> Self {
        let mut links = Vec::new();
        let mut current = Some(error);
        // Matches the depth the failure classifier walks.
        while let Some(link) = current {
            if links.len() >= 16 {
                break;
            }
            links.push(link.to_string());
            current = link.source();
        }
        let mut cause: Option<ErrorCause> = None;
        for message in links.into_iter().rev() {
            let mut link = ErrorCause::opaque(message);
            link.cause = cause.map(Arc::new);
            cause = Some(link);
        }
        cause.unwrap_or_default()
    }

    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    pub fn with_field(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    pub fn with_cause(mut self, cause: impl Into<ErrorCause>) -> Self {
        self.cause = Some(Arc::new(cause.into()));
        self
    }

    pub fn with_optional_cause(mut self, cause: Option<ErrorCause>) -> Self {
        self.cause = cause.map(Arc::new);
        self
    }

    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    pub fn field(&self, key: &str) -> Option<&Value> {
        self.fields.get(key)
    }

    pub fn str_field(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(Value::as_str)
    }

    pub fn cause(&self) -> Option<&ErrorCause> {
        self.cause.as_deref()
    }

    /// Every link from this one inward, at most 16 deep.
    pub fn chain(&self) -> impl Iterator<Item = &ErrorCause> {
        let mut current = Some(self);
        let mut depth = 0;
        std::iter::from_fn(move || {
            let link = current?;
            if depth >= 16 {
                return None;
            }
            depth += 1;
            current = link.cause();
            Some(link)
        })
    }

    /// True when any link carries `tag`.
    pub fn has_tag(&self, tag: &str) -> bool {
        self.chain().any(|link| link.tag() == Some(tag))
    }
}

impl fmt::Display for ErrorCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.tag, &self.message) {
            (Some(tag), Some(message)) => write!(f, "{tag}: {message}"),
            (Some(tag), None) => f.write_str(tag),
            (None, Some(message)) => f.write_str(message),
            (None, None) => f.write_str("unknown error"),
        }
    }
}

impl std::error::Error for ErrorCause {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|cause| cause as &(dyn std::error::Error + 'static))
    }
}

impl From<std::io::Error> for ErrorCause {
    fn from(error: std::io::Error) -> Self {
        Self::from_error(&error)
    }
}

impl From<serde_json::Error> for ErrorCause {
    fn from(error: serde_json::Error) -> Self {
        Self::from_error(&error)
    }
}

impl From<&str> for ErrorCause {
    fn from(message: &str) -> Self {
        Self::opaque(message)
    }
}

impl From<String> for ErrorCause {
    fn from(message: String) -> Self {
        Self::opaque(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_source_chain() {
        let inner = std::io::Error::other("inner");
        let cause = ErrorCause::tagged("Outer").with_cause(ErrorCause::from_error(&inner));
        let messages: Vec<_> = cause.chain().map(|link| link.to_string()).collect();
        assert_eq!(messages, ["Outer", "inner"]);
        assert!(cause.has_tag("Outer"));
        assert!(!cause.has_tag("inner"));
    }
}
