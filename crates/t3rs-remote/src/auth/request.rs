//! The transport-neutral view of an HTTP request that auth decisions need.
//!
//! `t3rs-server` owns the HTTP stack; it builds one of these per request so every rule in this
//! crate can be exercised without a socket.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthRequest {
    pub method: String,
    /// Absolute request URL as the client addressed it (after trusted proxy headers are applied).
    pub url: Option<String>,
    /// Header names are lower case.
    pub headers: BTreeMap<String, String>,
    pub cookies: BTreeMap<String, String>,
    /// Address of the TCP peer.
    pub remote_address: Option<String>,
}

impl AuthRequest {
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: Some(url.into()),
            ..Self::default()
        }
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.insert(name.to_ascii_lowercase(), value.into());
        self
    }

    pub fn with_cookie(mut self, name: &str, value: impl Into<String>) -> Self {
        self.cookies.insert(name.to_owned(), value.into());
        self
    }

    pub fn with_remote_address(mut self, address: impl Into<String>) -> Self {
        self.remote_address = Some(address.into());
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.cookies.get(name).map(String::as_str)
    }

    /// Parses a `Cookie` header into the cookie map (first occurrence of a name wins).
    pub fn with_cookie_header(mut self, header: &str) -> Self {
        for pair in header.split(';') {
            if let Some((name, value)) = pair.split_once('=') {
                self.cookies
                    .entry(name.trim().to_owned())
                    .or_insert_with(|| value.trim().to_owned());
            }
        }
        self
    }
}
