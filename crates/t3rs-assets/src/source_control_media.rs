//! Serving media from a source-control host through its authenticated driver.
//!
//! The response is described as data (status, headers, body) so any HTTP layer can send it.

use std::collections::BTreeMap;

use crate::clock::Clock;
use crate::file_preview::media_mime_type_from_file_name;
use crate::services::{BoxFuture, SourceControlMediaUrl};

const FORWARDED_REQUEST_HEADERS: &[&str] =
    &["range", "if-range", "if-none-match", "if-modified-since"];
const FORWARDED_304_RESPONSE_HEADERS: &[&str] = &["etag", "last-modified"];
const FORWARDED_RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "content-range",
    "accept-ranges",
    "etag",
    "last-modified",
];
const SVG_CONTENT_TYPE: &str = "image/svg+xml";
/// An SVG is a document: the policy the asset route gives a workspace SVG, so one embedded in a
/// body cannot run script against this origin.
pub const SVG_CONTENT_SECURITY_POLICY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; sandbox";
const NO_STORE: &str = "private, no-store";

/// Lower-cased header names to values.
pub type Headers = BTreeMap<String, String>;

/// A signed grant to fetch one media URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceControlMediaAsset {
    pub url: String,
    pub cwd: String,
    pub repository: Option<String>,
    pub expires_at: i64,
}

pub struct FetchMediaRequest<'a> {
    pub url: &'a str,
    pub headers: Headers,
    pub repository: Option<&'a str>,
}

/// What the host answered. `body` is whatever the HTTP layer streams; it is passed through
/// untouched.
pub struct FetchedMedia<B> {
    pub status: u16,
    pub headers: Headers,
    pub body: B,
}

/// The repository checked out at a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryIdentity {
    pub provider: String,
    pub owner: Option<String>,
    pub name: Option<String>,
}

/// The authenticated side of media fetching, owned by the source-control layer.
pub trait SourceControlMediaFetcher: Send + Sync {
    type Body: Send;

    /// Recognizes `url` as media on a known host.
    fn media_url(&self, url: &str) -> Option<SourceControlMediaUrl>;

    /// Fetches through the host's driver. `None` outside means the driver is off or cannot
    /// fetch media; `None` inside means the host could not be reached.
    fn fetch<'a>(
        &'a self,
        provider_kind: &'a str,
        request: FetchMediaRequest<'a>,
    ) -> BoxFuture<'a, Option<Option<FetchedMedia<Self::Body>>>>;

    fn repository_identity<'a>(&'a self, cwd: &'a str)
        -> BoxFuture<'a, Option<RepositoryIdentity>>;
}

pub struct MediaResponse<B> {
    pub status: u16,
    pub headers: Headers,
    /// Absent on every response that must not carry a body.
    pub body: Option<B>,
}

fn is_media_content_type(value: &str) -> bool {
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "image" | "video" | "audio"
    ) && !subtype.is_empty()
        && subtype
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_!#$&^.+-".contains(&byte))
}

/// How long the upstream still lets its bytes be reused. Bytes that can never change may be
/// kept for the signed URL's whole life unless the upstream forbids storing them; anything else
/// is kept no longer than the upstream's `max-age` less the age the bytes already had when they
/// arrived, and not at all when it says nothing.
fn upstream_fresh_seconds(headers: &Headers, immutable: bool, elapsed_seconds: i64) -> f64 {
    let cache_control = headers
        .get("cache-control")
        .map_or("", String::as_str)
        .to_lowercase();
    let directives: Vec<&str> = cache_control.split(',').map(str::trim).collect();
    if directives
        .iter()
        .any(|part| matches!(*part, "no-store" | "no-cache"))
    {
        return 0.0;
    }
    if immutable {
        return f64::INFINITY;
    }
    let max_age = directives.iter().find_map(|part| {
        let digits = part.strip_prefix("max-age=")?;
        (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| digits.parse::<f64>().ok())
            .flatten()
    });
    let Some(max_age) = max_age else {
        return 0.0;
    };
    // An unreadable Age means the age is unknown, so nothing is fresh.
    let age = match headers.get("age") {
        None => 0.0,
        Some(value) => match value.trim().parse::<f64>() {
            Ok(age) if age.is_finite() && age >= 0.0 => age,
            _ => return 0.0,
        },
    };
    max_age - age - elapsed_seconds as f64
}

fn empty<B>(status: u16, headers: Headers) -> MediaResponse<B> {
    MediaResponse {
        status,
        headers,
        body: None,
    }
}

/// Fetches the media a signed URL names and decides how the client may use the answer.
///
/// `request_headers` must use lower-cased names.
pub async fn source_control_media_response<F: SourceControlMediaFetcher + ?Sized>(
    fetcher: &F,
    clock: &dyn Clock,
    asset: &SourceControlMediaAsset,
    request_headers: &Headers,
) -> MediaResponse<F::Body> {
    let requested_at = clock.now_ms();
    let mut headers = Headers::new();
    headers.insert("cache-control".into(), NO_STORE.into());
    headers.insert("x-content-type-options".into(), "nosniff".into());

    let Some(media) = fetcher.media_url(&asset.url) else {
        return empty(404, headers);
    };
    let forwarded: Headers = FORWARDED_REQUEST_HEADERS
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), request_headers.get(*name)?.clone())))
        .collect();
    // Clients that predate `repository` fall back to the repository checked out at `cwd`.
    let mut repository = asset.repository.clone();
    if repository.is_none() {
        if let Some(identity) = fetcher.repository_identity(&asset.cwd).await {
            if identity.provider == media.provider_kind {
                if let (Some(owner), Some(name)) = (
                    identity.owner.filter(|owner| !owner.is_empty()),
                    identity.name.filter(|name| !name.is_empty()),
                ) {
                    repository = Some(format!("{owner}/{name}"));
                }
            }
        }
    }
    let fetched = fetcher
        .fetch(
            &media.provider_kind,
            FetchMediaRequest {
                url: &asset.url,
                headers: forwarded,
                repository: repository.as_deref(),
            },
        )
        .await;
    let Some(fetched) = fetched else {
        return empty(404, headers);
    };
    let Some(response) = fetched else {
        return empty(502, headers);
    };
    // It carries none of the upstream entity headers: a `content-length` with no body behind it
    // holds the connection open until the browser gives up on it.
    if response.status >= 400 {
        let status = if response.status >= 500 {
            502
        } else {
            response.status
        };
        return empty(status, headers);
    }
    let cache_control_for = |received_at: i64| {
        let elapsed_seconds = (received_at - requested_at + 999).div_euclid(1000);
        let max_age = ((asset.expires_at - received_at) as f64 / 1000.0)
            .min(upstream_fresh_seconds(
                &response.headers,
                media.immutable,
                elapsed_seconds,
            ))
            .floor();
        if max_age > 0.0 {
            format!("private, max-age={max_age:.0}")
        } else {
            NO_STORE.to_owned()
        }
    };
    if response.status == 304 {
        for name in FORWARDED_304_RESPONSE_HEADERS {
            if let Some(value) = response.headers.get(*name) {
                headers.insert((*name).to_owned(), value.clone());
            }
        }
        headers.insert("cache-control".into(), cache_control_for(clock.now_ms()));
        return empty(304, headers);
    }
    let upstream_type = response
        .headers
        .get("content-type")
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_lowercase())
        .unwrap_or_default();
    let content_type = if is_media_content_type(&upstream_type) {
        upstream_type
    } else {
        media_mime_type_from_file_name(&media.file_name)
            .unwrap_or("")
            .to_owned()
    };
    if !is_media_content_type(&content_type) {
        return empty(415, headers);
    }
    for name in FORWARDED_RESPONSE_HEADERS {
        if let Some(value) = response.headers.get(*name) {
            headers.insert((*name).to_owned(), value.clone());
        }
    }
    // Measured after the upstream answered: a slow upstream uses up both lifetimes.
    headers.insert("cache-control".into(), cache_control_for(clock.now_ms()));
    if content_type == SVG_CONTENT_TYPE {
        headers.insert(
            "content-security-policy".into(),
            SVG_CONTENT_SECURITY_POLICY.into(),
        );
    }
    headers.insert("content-type".into(), content_type);
    MediaResponse {
        status: response.status,
        headers,
        body: Some(response.body),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use std::sync::Mutex;

    const NOW: i64 = 1_700_000_000_000;

    #[derive(Default)]
    struct FakeHost {
        driver_off: bool,
        unreachable: bool,
        immutable: bool,
        status: u16,
        response_headers: Headers,
        identity: Option<RepositoryIdentity>,
        /// Milliseconds the fetch takes on the shared clock.
        latency_ms: i64,
        clock: Option<std::sync::Arc<ManualClock>>,
        seen: Mutex<Vec<(Headers, Option<String>)>>,
    }

    impl SourceControlMediaFetcher for FakeHost {
        type Body = &'static str;

        fn media_url(&self, url: &str) -> Option<SourceControlMediaUrl> {
            let file_name = url.strip_prefix("https://github.com/user-attachments/assets/")?;
            Some(SourceControlMediaUrl {
                provider_kind: "github".into(),
                fetch_url: url.to_owned(),
                file_name: file_name.to_owned(),
                immutable: self.immutable,
            })
        }

        fn fetch<'a>(
            &'a self,
            _provider_kind: &'a str,
            request: FetchMediaRequest<'a>,
        ) -> BoxFuture<'a, Option<Option<FetchedMedia<Self::Body>>>> {
            Box::pin(async move {
                self.seen
                    .lock()
                    .unwrap()
                    .push((request.headers, request.repository.map(str::to_owned)));
                if let Some(clock) = &self.clock {
                    clock.advance(self.latency_ms);
                }
                if self.driver_off {
                    return None;
                }
                if self.unreachable {
                    return Some(None);
                }
                Some(Some(FetchedMedia {
                    status: self.status,
                    headers: self.response_headers.clone(),
                    body: "bytes",
                }))
            })
        }

        fn repository_identity<'a>(
            &'a self,
            _cwd: &'a str,
        ) -> BoxFuture<'a, Option<RepositoryIdentity>> {
            Box::pin(async move { self.identity.clone() })
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn asset(file: &str) -> SourceControlMediaAsset {
        SourceControlMediaAsset {
            url: format!("https://github.com/user-attachments/assets/{file}"),
            cwd: "/w".into(),
            repository: None,
            expires_at: NOW + 3_600_000,
        }
    }

    async fn respond(
        host: &FakeHost,
        asset: &SourceControlMediaAsset,
        request: &Headers,
    ) -> MediaResponse<&'static str> {
        let clock = host
            .clock
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(ManualClock::new(NOW)));
        source_control_media_response(host, clock.as_ref(), asset, request).await
    }

    #[tokio::test]
    async fn streams_media_with_safe_headers() {
        let host = FakeHost {
            status: 206,
            response_headers: headers(&[
                ("content-type", "Image/PNG; charset=binary"),
                ("content-length", "5"),
                ("content-range", "bytes 0-4/10"),
                ("etag", "\"e\""),
                ("set-cookie", "session=1"),
                ("cache-control", "max-age=600"),
                ("age", "100"),
            ]),
            identity: Some(RepositoryIdentity {
                provider: "github".into(),
                owner: Some("o".into()),
                name: Some("r".into()),
            }),
            ..FakeHost::default()
        };
        let request = headers(&[
            ("range", "bytes=0-4"),
            ("cookie", "secret"),
            ("if-none-match", "\"x\""),
        ]);
        let response = respond(&host, &asset("a.png"), &request).await;
        assert_eq!(response.status, 206);
        assert_eq!(response.body, Some("bytes"));
        assert_eq!(
            response.headers,
            headers(&[
                ("cache-control", "private, max-age=500"),
                ("content-length", "5"),
                ("content-range", "bytes 0-4/10"),
                ("content-type", "image/png"),
                ("etag", "\"e\""),
                ("x-content-type-options", "nosniff"),
            ])
        );
        let seen = host.seen.lock().unwrap();
        assert_eq!(
            seen[0].0,
            headers(&[("range", "bytes=0-4"), ("if-none-match", "\"x\"")])
        );
        assert_eq!(seen[0].1.as_deref(), Some("o/r"));
    }

    #[tokio::test]
    async fn cache_lifetime_is_the_smaller_of_both_and_counts_latency() {
        let clock = std::sync::Arc::new(ManualClock::new(NOW));
        let mut host = FakeHost {
            status: 200,
            response_headers: headers(&[
                ("content-type", "image/png"),
                ("cache-control", "public, max-age=600"),
            ]),
            latency_ms: 1_500,
            clock: Some(clock.clone()),
            ..FakeHost::default()
        };
        let response = respond(&host, &asset("a.png"), &Headers::new()).await;
        assert_eq!(response.headers["cache-control"], "private, max-age=598");

        // Immutable bytes live as long as the signed URL, less the time already spent.
        clock.set(NOW);
        host.immutable = true;
        let response = respond(&host, &asset("a.png"), &Headers::new()).await;
        assert_eq!(response.headers["cache-control"], "private, max-age=3598");

        clock.set(NOW);
        host.response_headers
            .insert("cache-control".into(), "no-cache".into());
        let response = respond(&host, &asset("a.png"), &Headers::new()).await;
        assert_eq!(response.headers["cache-control"], NO_STORE);

        clock.set(NOW);
        host.immutable = false;
        host.response_headers
            .insert("cache-control".into(), "max-age=600".into());
        host.response_headers.insert("age".into(), "soon".into());
        let response = respond(&host, &asset("a.png"), &Headers::new()).await;
        assert_eq!(response.headers["cache-control"], NO_STORE);

        clock.set(NOW);
        host.response_headers.remove("age");
        host.response_headers.remove("cache-control");
        let response = respond(&host, &asset("a.png"), &Headers::new()).await;
        assert_eq!(response.headers["cache-control"], NO_STORE);
    }

    #[tokio::test]
    async fn falls_back_to_the_file_name_and_rejects_non_media() {
        let mut host = FakeHost {
            status: 200,
            response_headers: headers(&[("content-type", "application/octet-stream")]),
            ..FakeHost::default()
        };
        let response = respond(&host, &asset("clip.mp4"), &Headers::new()).await;
        assert_eq!(response.headers["content-type"], "video/mp4");

        let response = respond(&host, &asset("page.html"), &Headers::new()).await;
        assert_eq!(response.status, 415);
        assert!(response.body.is_none());
        assert!(!response.headers.contains_key("content-type"));

        host.response_headers
            .insert("content-type".into(), "text/html".into());
        assert_eq!(
            respond(&host, &asset("a.bin"), &Headers::new())
                .await
                .status,
            415
        );
    }

    #[tokio::test]
    async fn svg_is_sandboxed() {
        let host = FakeHost {
            status: 200,
            response_headers: headers(&[("content-type", "image/svg+xml")]),
            ..FakeHost::default()
        };
        let response = respond(&host, &asset("a.svg"), &Headers::new()).await;
        assert_eq!(
            response.headers["content-security-policy"],
            SVG_CONTENT_SECURITY_POLICY
        );
    }

    #[tokio::test]
    async fn not_modified_carries_only_validators() {
        let host = FakeHost {
            status: 304,
            response_headers: headers(&[
                ("etag", "\"e\""),
                ("content-length", "5"),
                ("cache-control", "max-age=60"),
            ]),
            ..FakeHost::default()
        };
        let response = respond(&host, &asset("a.png"), &Headers::new()).await;
        assert_eq!(response.status, 304);
        assert!(response.body.is_none());
        assert_eq!(
            response.headers,
            headers(&[
                ("cache-control", "private, max-age=60"),
                ("etag", "\"e\""),
                ("x-content-type-options", "nosniff")
            ])
        );
    }

    #[tokio::test]
    async fn failures_never_carry_upstream_headers() {
        let failing = |status| FakeHost {
            status,
            response_headers: headers(&[("content-length", "100"), ("content-type", "image/png")]),
            ..FakeHost::default()
        };
        for (upstream, expected) in [(404, 404), (403, 403), (500, 502), (503, 502)] {
            let response = respond(&failing(upstream), &asset("a.png"), &Headers::new()).await;
            assert_eq!(response.status, expected);
            assert!(response.body.is_none());
            assert_eq!(
                response.headers,
                headers(&[
                    ("cache-control", NO_STORE),
                    ("x-content-type-options", "nosniff")
                ])
            );
        }

        let unreachable = FakeHost {
            unreachable: true,
            ..FakeHost::default()
        };
        assert_eq!(
            respond(&unreachable, &asset("a.png"), &Headers::new())
                .await
                .status,
            502
        );
        let off = FakeHost {
            driver_off: true,
            ..FakeHost::default()
        };
        assert_eq!(
            respond(&off, &asset("a.png"), &Headers::new()).await.status,
            404
        );

        let unknown = SourceControlMediaAsset {
            url: "https://evil.example/a.png".into(),
            ..asset("a.png")
        };
        let host = FakeHost {
            status: 200,
            ..FakeHost::default()
        };
        assert_eq!(respond(&host, &unknown, &Headers::new()).await.status, 404);
        assert!(host.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_signed_repository_wins_over_the_checkout() {
        let host = FakeHost {
            status: 200,
            response_headers: headers(&[("content-type", "image/png")]),
            identity: Some(RepositoryIdentity {
                provider: "gitlab".into(),
                owner: Some("o".into()),
                name: Some("r".into()),
            }),
            ..FakeHost::default()
        };
        respond(&host, &asset("a.png"), &Headers::new()).await;
        // Another host's checkout says nothing about this URL's repository.
        assert_eq!(host.seen.lock().unwrap()[0].1, None);

        let signed = SourceControlMediaAsset {
            repository: Some("x/y".into()),
            ..asset("a.png")
        };
        respond(&host, &signed, &Headers::new()).await;
        assert_eq!(host.seen.lock().unwrap()[1].1.as_deref(), Some("x/y"));
    }
}
