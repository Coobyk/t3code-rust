//! Signed attachment uploads.
//!
//! A client asks for an upload URL, then POSTs exactly the promised bytes to
//! it. The upload is stored under a `pending-` identifier until a thread
//! claims it. A stored upload is immutable: a second upload to the same URL
//! succeeds only when it carries the same bytes.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use t3rs_contracts::{
    AttachmentCreateUploadUrlInput, AttachmentCreateUploadUrlResult,
    AttachmentUploadSigningKeyError, ATTACHMENT_UPLOAD_URL_TTL_MS,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::attachment_paths::resolve_attachment_relative_path;
use crate::attachment_store::{
    attachment_file_extension, create_pending_attachment_id, is_pending_attachment_id,
    resolve_attachment_path_by_id, sweep_stale_pending_attachments,
};
use crate::clock::Clock;
use crate::image_mime::{infer_image_extension, is_svg_attachment};
use crate::services::DocumentText;
use crate::signer::{base64_url_decode_utf8, base64_url_encode, PayloadSigner};

pub const ATTACHMENT_UPLOAD_ROUTE_PREFIX: &str = "/api/attachments/upload";

const PENDING_ATTACHMENT_SWEEP_INTERVAL_MS: i64 = 15 * 60_000;
const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentUploadType {
    #[default]
    Image,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum UploadClaimsKind {
    #[serde(rename = "attachment-upload")]
    AttachmentUpload,
}

/// What a signed upload URL permits: one attachment of exactly this size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentUploadClaims {
    version: ClaimsVersion,
    kind: UploadClaimsKind,
    /// Absent on URLs minted before file uploads existed.
    #[serde(default)]
    pub r#type: AttachmentUploadType,
    pub attachment_id: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub expires_at: i64,
}

/// The literal `1`; any other claims version fails to decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ClaimsVersion;

impl Serialize for ClaimsVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(1)
    }
}

impl<'de> Deserialize<'de> for ClaimsVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Number(number) if number.as_f64() == Some(1.0) => Ok(Self),
            other => Err(serde::de::Error::custom(format_args!(
                "unsupported claims version {other}"
            ))),
        }
    }
}

/// Why an upload was not stored, with the HTTP status the route answers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct StoreAttachmentUploadError {
    pub status: u16,
    pub detail: String,
}

impl StoreAttachmentUploadError {
    fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }

    fn size_mismatch(received: u64, expected: u64) -> Self {
        Self::new(
            400,
            format!("Body was {received} bytes, expected {expected}."),
        )
    }
}

/// Issues upload URLs and stores what is posted to them.
pub struct AttachmentUploads {
    attachments_dir: PathBuf,
    signer: Arc<dyn PayloadSigner>,
    clock: Arc<dyn Clock>,
    documents: Arc<dyn DocumentText>,
    last_pending_sweep: Mutex<HashMap<PathBuf, i64>>,
}

struct UploadRequest<'a> {
    upload_type: AttachmentUploadType,
    name: &'a str,
    mime_type: &'a str,
    size_bytes: u64,
}

fn upload_request(input: &AttachmentCreateUploadUrlInput) -> UploadRequest<'_> {
    match input {
        AttachmentCreateUploadUrlInput::AttachmentCreateUploadUrlInputVariant1(image) => {
            UploadRequest {
                upload_type: AttachmentUploadType::Image,
                name: &image.name,
                mime_type: image.mime_type.as_str(),
                size_bytes: image.size_bytes,
            }
        }
        AttachmentCreateUploadUrlInput::AttachmentCreateUploadUrlInputVariant2(file) => {
            UploadRequest {
                upload_type: AttachmentUploadType::File,
                name: &file.name,
                mime_type: &file.mime_type,
                size_bytes: file.size_bytes,
            }
        }
    }
}

impl AttachmentUploads {
    pub fn new(
        attachments_dir: impl Into<PathBuf>,
        signer: Arc<dyn PayloadSigner>,
        clock: Arc<dyn Clock>,
        documents: Arc<dyn DocumentText>,
    ) -> Self {
        Self {
            attachments_dir: attachments_dir.into(),
            signer,
            clock,
            documents,
            last_pending_sweep: Mutex::new(HashMap::new()),
        }
    }

    pub fn attachments_dir(&self) -> &Path {
        &self.attachments_dir
    }

    /// Whether this call is the one that should sweep: at most once per interval per directory.
    fn take_sweep_turn(&self, now_ms: i64) -> bool {
        let mut sweeps = self
            .last_pending_sweep
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match sweeps.get(&self.attachments_dir) {
            Some(previous) if now_ms - previous < PENDING_ATTACHMENT_SWEEP_INTERVAL_MS => false,
            _ => {
                sweeps.insert(self.attachments_dir.clone(), now_ms);
                true
            }
        }
    }

    /// Mints a signed URL for one upload, sweeping expired uploads on the way.
    pub async fn issue_upload_url(
        &self,
        input: &AttachmentCreateUploadUrlInput,
    ) -> Result<AttachmentCreateUploadUrlResult, AttachmentUploadSigningKeyError> {
        let now_ms = self.clock.now_ms();
        if self.take_sweep_turn(now_ms) {
            let attachments_dir = self.attachments_dir.clone();
            let deleted = tokio::task::spawn_blocking(move || {
                sweep_stale_pending_attachments(&attachments_dir, now_ms)
            })
            .await
            .unwrap_or(0);
            if deleted > 0 {
                tracing::info!(deleted, "Removed expired attachment uploads.");
            }
        }

        let request = upload_request(input);
        let needs_svg_suffix = request.upload_type == AttachmentUploadType::File
            && is_svg_attachment(request.name, request.mime_type)
            && !request.name.to_ascii_lowercase().ends_with(".svg");
        let name = if needs_svg_suffix {
            format!("{}.svg", request.name)
        } else {
            request.name.to_owned()
        };
        let extension = (request.upload_type == AttachmentUploadType::File)
            .then(|| attachment_file_extension(&name));
        let attachment_id = create_pending_attachment_id(extension.as_deref());
        let expires_at = now_ms + ATTACHMENT_UPLOAD_URL_TTL_MS;
        let claims = AttachmentUploadClaims {
            version: ClaimsVersion,
            kind: UploadClaimsKind::AttachmentUpload,
            r#type: request.upload_type,
            attachment_id: attachment_id.clone(),
            name,
            mime_type: request.mime_type.to_owned(),
            size_bytes: request.size_bytes,
            expires_at,
        };
        let signing_error = |cause: String| AttachmentUploadSigningKeyError {
            tag: Default::default(),
            cause: serde_json::Value::String(cause),
        };
        let encoded_payload = base64_url_encode(
            serde_json::to_string(&claims).map_err(|error| signing_error(error.to_string()))?,
        );
        let signature = self
            .signer
            .sign(&encoded_payload)
            .map_err(|error| signing_error(error.to_string()))?;
        Ok(AttachmentCreateUploadUrlResult {
            attachment_id,
            relative_url: format!("{ATTACHMENT_UPLOAD_ROUTE_PREFIX}/{encoded_payload}.{signature}"),
            expires_at: expires_at as f64,
        })
    }

    /// The claims of a token that is correctly signed and not expired.
    pub fn validate_upload_token(&self, token: &str) -> Option<AttachmentUploadClaims> {
        let mut segments = token.split('.');
        let (encoded_payload, signature) = (segments.next()?, segments.next()?);
        if encoded_payload.is_empty() || signature.is_empty() || segments.next().is_some() {
            return None;
        }
        match self.signer.verify(encoded_payload, signature) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(cause) => {
                tracing::error!(%cause, "Failed to load the attachment upload signing key.");
                return None;
            }
        }
        let claims: AttachmentUploadClaims =
            serde_json::from_str(&base64_url_decode_utf8(encoded_payload)?).ok()?;
        (claims.expires_at > self.clock.now_ms()).then_some(claims)
    }

    /// Whether a `Content-Length` header agrees with the claimed size. A missing header is fine:
    /// the body is counted as it arrives.
    pub fn content_length_matches(claims: &AttachmentUploadClaims, header: Option<&str>) -> bool {
        match header {
            None => true,
            Some(value) => value.trim().parse::<u64>() == Ok(claims.size_bytes),
        }
    }

    /// Stores an in-memory upload body.
    pub async fn store_upload_bytes(
        &self,
        claims: &AttachmentUploadClaims,
        body: &[u8],
    ) -> Result<(), StoreAttachmentUploadError> {
        if body.len() as u64 != claims.size_bytes {
            return Err(StoreAttachmentUploadError::size_mismatch(
                body.len() as u64,
                claims.size_bytes,
            ));
        }
        self.store_upload(claims, body).await
    }

    /// Streams an upload body to disk and publishes it without replacing an existing upload.
    ///
    /// Reading stops as soon as the body exceeds the claimed size, so an oversized request
    /// cannot fill the disk.
    pub async fn store_upload<R>(
        &self,
        claims: &AttachmentUploadClaims,
        body: R,
    ) -> Result<(), StoreAttachmentUploadError>
    where
        R: AsyncRead + Unpin,
    {
        let extension = match claims.r#type {
            AttachmentUploadType::File => attachment_file_extension(&claims.name),
            AttachmentUploadType::Image => {
                infer_image_extension(&claims.mime_type, Some(&claims.name))
            }
        };
        let relative_path = format!("{}{extension}", claims.attachment_id);
        let final_path = resolve_attachment_relative_path(&self.attachments_dir, &relative_path);
        let part_path = resolve_attachment_relative_path(
            &self.attachments_dir,
            &format!("{relative_path}.{}.part", Uuid::new_v4()),
        );
        let (Some(final_path), Some(part_path)) = (final_path, part_path) else {
            return Err(StoreAttachmentUploadError::new(
                500,
                "Failed to resolve attachment path.",
            ));
        };

        let stored = self
            .write_and_publish(claims, body, &part_path, &final_path)
            .await;
        // The partial file never outlives the request, whatever happened to it.
        let _ = tokio::fs::remove_file(&part_path).await;
        match stored {
            Ok(result) => result,
            Err(cause) => {
                tracing::error!(
                    attachment_id = %claims.attachment_id,
                    %cause,
                    "Failed to persist attachment upload."
                );
                Err(StoreAttachmentUploadError::new(
                    500,
                    "Failed to persist upload.",
                ))
            }
        }
    }

    async fn write_and_publish<R>(
        &self,
        claims: &AttachmentUploadClaims,
        mut body: R,
        part_path: &Path,
        final_path: &Path,
    ) -> io::Result<Result<(), StoreAttachmentUploadError>>
    where
        R: AsyncRead + Unpin,
    {
        if let Some(parent) = final_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut received_bytes = 0u64;
        {
            let mut part = tokio::fs::File::create(part_path).await?;
            let mut chunk = vec![0u8; UPLOAD_CHUNK_BYTES];
            loop {
                let read = body.read(&mut chunk).await?;
                if read == 0 {
                    break;
                }
                received_bytes += read as u64;
                if received_bytes > claims.size_bytes {
                    break;
                }
                part.write_all(&chunk[..read]).await?;
            }
            part.flush().await?;
        }
        if received_bytes != claims.size_bytes {
            return Ok(Err(StoreAttachmentUploadError::size_mismatch(
                received_bytes,
                claims.size_bytes,
            )));
        }

        // Publishing without replacement keeps an upload and its cached text immutable.
        if !publish_exclusive(part_path, final_path).await? {
            let conflict = || StoreAttachmentUploadError::new(409, "Attachment already uploaded.");
            if tokio::fs::metadata(final_path).await?.len() != received_bytes {
                return Ok(Err(conflict()));
            }
            let (uploaded, existing) =
                tokio::try_join!(sha256_file(part_path), sha256_file(final_path))?;
            if uploaded != existing {
                return Ok(Err(conflict()));
            }
        }
        self.documents.ensure(final_path).await;
        Ok(Ok(()))
    }

    /// Removes an upload no thread has claimed, with its extracted text. Claimed attachments and
    /// unknown identifiers are left alone.
    pub async fn delete_pending_attachment(&self, attachment_id: &str) {
        if !is_pending_attachment_id(attachment_id) {
            return;
        }
        let Some(attachment_path) =
            resolve_attachment_path_by_id(&self.attachments_dir, attachment_id)
        else {
            return;
        };
        let _ = tokio::fs::remove_file(&attachment_path).await;
        let _ = tokio::fs::remove_file(sidecar_path(&attachment_path)).await;
    }
}

/// `<path>.txt`, where a document's extracted text is kept.
pub(crate) fn sidecar_path(path: &Path) -> PathBuf {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push(".txt");
    PathBuf::from(sidecar)
}

/// Links, or failing that copies, `source` to `destination` only when nothing is there yet.
/// Returns whether this call created `destination`.
async fn publish_exclusive(source: &Path, destination: &Path) -> io::Result<bool> {
    match tokio::fs::hard_link(source, destination).await {
        Ok(()) => return Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        // Some file systems cannot hard-link; copy without replacing instead.
        Err(_) => {}
    }
    let mut target = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await
    {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error),
    };
    let copied = async {
        let mut reader = tokio::fs::File::open(source).await?;
        tokio::io::copy(&mut reader, &mut target).await?;
        target.flush().await
    }
    .await;
    if let Err(error) = copied {
        // A half-written destination would be served as the attachment forever.
        drop(target);
        let _ = tokio::fs::remove_file(destination).await;
        return Err(error);
    }
    Ok(true)
}

async fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; UPLOAD_CHUNK_BYTES];
    loop {
        let read = file.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::services::BoxFuture;
    use std::sync::Mutex;

    /// Records which paths were offered for text extraction and writes a sidecar for `.docx`.
    #[derive(Default)]
    pub struct RecordingDocuments {
        pub ensured: Mutex<Vec<PathBuf>>,
    }

    impl DocumentText for RecordingDocuments {
        fn ensure<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Option<PathBuf>> {
            Box::pin(async move {
                self.ensured.lock().unwrap().push(path.to_path_buf());
                if path
                    .extension()
                    .is_some_and(|extension| extension == "docx")
                {
                    let sidecar = sidecar_path(path);
                    tokio::fs::write(&sidecar, b"extracted").await.ok()?;
                    return Some(sidecar);
                }
                None
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::RecordingDocuments;
    use super::*;
    use crate::attachment_store::parse_attachment_file_extension;
    use crate::clock::ManualClock;
    use crate::signer::test_support::FakeSecrets;
    use crate::signer::HmacPayloadSigner;
    use std::sync::atomic::Ordering;
    use t3rs_contracts::{
        AttachmentCreateUploadUrlInputVariant1, AttachmentCreateUploadUrlInputVariant1MimeType,
        AttachmentCreateUploadUrlInputVariant2,
    };

    struct Fixture {
        dir: tempfile::TempDir,
        clock: Arc<ManualClock>,
        documents: Arc<RecordingDocuments>,
        secrets: Arc<FakeSecrets>,
        uploads: AttachmentUploads,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let documents = Arc::new(RecordingDocuments::default());
        let secrets = Arc::new(FakeSecrets::default());
        let uploads = AttachmentUploads::new(
            dir.path(),
            Arc::new(HmacPayloadSigner::asset_access(secrets.clone())),
            clock.clone(),
            documents.clone(),
        );
        Fixture {
            dir,
            clock,
            documents,
            secrets,
            uploads,
        }
    }

    fn image_input(name: &str, size_bytes: u64) -> AttachmentCreateUploadUrlInput {
        AttachmentCreateUploadUrlInput::AttachmentCreateUploadUrlInputVariant1(
            AttachmentCreateUploadUrlInputVariant1 {
                r#type: None,
                name: name.to_owned(),
                mime_type: AttachmentCreateUploadUrlInputVariant1MimeType::ImagePng,
                size_bytes,
            },
        )
    }

    fn file_input(name: &str, mime_type: &str, size_bytes: u64) -> AttachmentCreateUploadUrlInput {
        AttachmentCreateUploadUrlInput::AttachmentCreateUploadUrlInputVariant2(
            AttachmentCreateUploadUrlInputVariant2 {
                r#type: Default::default(),
                name: name.to_owned(),
                mime_type: mime_type.to_owned(),
                size_bytes,
            },
        )
    }

    fn token(result: &AttachmentCreateUploadUrlResult) -> &str {
        result
            .relative_url
            .strip_prefix("/api/attachments/upload/")
            .unwrap()
    }

    async fn issue(
        fixture: &Fixture,
        input: AttachmentCreateUploadUrlInput,
    ) -> (AttachmentCreateUploadUrlResult, AttachmentUploadClaims) {
        let result = fixture.uploads.issue_upload_url(&input).await.unwrap();
        let claims = fixture
            .uploads
            .validate_upload_token(token(&result))
            .unwrap();
        (result, claims)
    }

    #[tokio::test]
    async fn issues_a_verifiable_url_that_expires() {
        let fixture = fixture();
        let (result, claims) = issue(&fixture, image_input("shot.png", 5)).await;
        assert!(is_pending_attachment_id(&result.attachment_id));
        assert_eq!(parse_attachment_file_extension(&result.attachment_id), None);
        assert_eq!(result.expires_at, 1_700_000_600_000.0);
        assert_eq!(claims.attachment_id, result.attachment_id);
        assert_eq!(claims.r#type, AttachmentUploadType::Image);
        assert_eq!(claims.size_bytes, 5);

        fixture.clock.advance(ATTACHMENT_UPLOAD_URL_TTL_MS - 1);
        assert!(fixture
            .uploads
            .validate_upload_token(token(&result))
            .is_some());
        fixture.clock.advance(1);
        assert!(fixture
            .uploads
            .validate_upload_token(token(&result))
            .is_none());
    }

    #[tokio::test]
    async fn rejects_tampered_and_malformed_tokens() {
        let fixture = fixture();
        let (result, _) = issue(&fixture, image_input("shot.png", 5)).await;
        let token = token(&result);
        let (payload, signature) = token.split_once('.').unwrap();

        let forged = base64_url_encode(
            base64_url_decode_utf8(payload)
                .unwrap()
                .replace("\"sizeBytes\":5", "\"sizeBytes\":5000"),
        );
        assert!(fixture
            .uploads
            .validate_upload_token(&format!("{forged}.{signature}"))
            .is_none());
        assert!(fixture.uploads.validate_upload_token(payload).is_none());
        assert!(fixture
            .uploads
            .validate_upload_token(&format!("{token}.extra"))
            .is_none());
        assert!(fixture
            .uploads
            .validate_upload_token(&format!(".{signature}"))
            .is_none());
        assert!(fixture.uploads.validate_upload_token("").is_none());

        // A validly signed payload of another kind is not an upload grant.
        let other = base64_url_encode(
            r#"{"version":1,"kind":"attachment","attachmentId":"x","expiresAt":99999999999999}"#,
        );
        let signer = HmacPayloadSigner::asset_access(fixture.secrets.clone());
        let other_signature = signer.sign(&other).unwrap();
        assert!(fixture
            .uploads
            .validate_upload_token(&format!("{other}.{other_signature}"))
            .is_none());
    }

    #[tokio::test]
    async fn signing_key_failures_surface_on_issue_and_fail_closed_on_validate() {
        let fixture = fixture();
        let (result, _) = issue(&fixture, image_input("shot.png", 5)).await;

        let broken_secrets = Arc::new(FakeSecrets::default());
        broken_secrets.failing.store(true, Ordering::SeqCst);
        let broken = AttachmentUploads::new(
            fixture.dir.path(),
            Arc::new(HmacPayloadSigner::asset_access(broken_secrets)),
            fixture.clock.clone(),
            fixture.documents.clone(),
        );
        assert!(broken
            .issue_upload_url(&image_input("a.png", 1))
            .await
            .is_err());
        assert!(broken.validate_upload_token(token(&result)).is_none());
    }

    #[tokio::test]
    async fn claims_without_a_type_default_to_image() {
        let fixture = fixture();
        let payload = base64_url_encode(
            r#"{"version":1,"kind":"attachment-upload","attachmentId":"pending-123e4567-e89b-12d3-a456-426614174000","name":"a.png","mimeType":"image/png","sizeBytes":1,"expiresAt":1700000000001}"#,
        );
        let signer = HmacPayloadSigner::asset_access(fixture.secrets.clone());
        let token = format!("{payload}.{}", signer.sign(&payload).unwrap());
        let claims = fixture.uploads.validate_upload_token(&token).unwrap();
        assert_eq!(claims.r#type, AttachmentUploadType::Image);

        let v2 = base64_url_encode(
            r#"{"version":2,"kind":"attachment-upload","attachmentId":"x","name":"a","mimeType":"image/png","sizeBytes":1,"expiresAt":1700000000001}"#,
        );
        let token = format!("{v2}.{}", signer.sign(&v2).unwrap());
        assert!(fixture.uploads.validate_upload_token(&token).is_none());
    }

    #[tokio::test]
    async fn file_uploads_carry_their_extension_and_svg_gets_one() {
        let fixture = fixture();
        let (result, claims) =
            issue(&fixture, file_input("Report.PDF", "application/pdf", 3)).await;
        assert_eq!(
            parse_attachment_file_extension(&result.attachment_id).as_deref(),
            Some("pdf")
        );
        assert_eq!(claims.r#type, AttachmentUploadType::File);

        let (result, claims) = issue(&fixture, file_input("logo", "image/svg+xml", 3)).await;
        assert_eq!(claims.name, "logo.svg");
        assert_eq!(
            parse_attachment_file_extension(&result.attachment_id).as_deref(),
            Some("svg")
        );

        let (result, _) = issue(&fixture, file_input("upload.part", "text/plain", 3)).await;
        assert_eq!(
            parse_attachment_file_extension(&result.attachment_id).as_deref(),
            Some("bin")
        );
    }

    #[tokio::test]
    async fn stores_an_upload_and_cleans_up_the_partial_file() {
        let fixture = fixture();
        let (result, claims) = issue(&fixture, image_input("shot.png", 5)).await;
        fixture
            .uploads
            .store_upload_bytes(&claims, b"hello")
            .await
            .unwrap();

        let stored = fixture
            .dir
            .path()
            .join(format!("{}.png", result.attachment_id));
        assert_eq!(std::fs::read(&stored).unwrap(), b"hello");
        let names: Vec<_> = std::fs::read_dir(fixture.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert_eq!(
            *fixture.documents.ensured.lock().unwrap(),
            vec![stored.clone()]
        );
        assert_eq!(
            resolve_attachment_path_by_id(fixture.dir.path(), &result.attachment_id),
            Some(stored)
        );
    }

    #[tokio::test]
    async fn rejects_bodies_of_the_wrong_size() {
        let fixture = fixture();
        let (_, claims) = issue(&fixture, image_input("shot.png", 5)).await;

        let error = fixture
            .uploads
            .store_upload_bytes(&claims, b"hell")
            .await
            .unwrap_err();
        assert_eq!(
            (error.status, error.detail.as_str()),
            (400, "Body was 4 bytes, expected 5.")
        );

        // Streamed bodies are counted as they arrive.
        let error = fixture
            .uploads
            .store_upload(&claims, &b"hi"[..])
            .await
            .unwrap_err();
        assert_eq!(
            (error.status, error.detail.as_str()),
            (400, "Body was 2 bytes, expected 5.")
        );
        let error = fixture
            .uploads
            .store_upload(&claims, &b"hello world"[..])
            .await
            .unwrap_err();
        assert_eq!(error.status, 400);
        assert_eq!(std::fs::read_dir(fixture.dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn an_oversized_stream_is_not_written_past_the_claimed_size() {
        let fixture = fixture();
        let (_, claims) = issue(&fixture, image_input("shot.png", 10)).await;
        // An endless body: storing must stop reading rather than fill the disk.
        let error = fixture
            .uploads
            .store_upload(&claims, tokio::io::repeat(7))
            .await
            .unwrap_err();
        assert_eq!(error.status, 400);
        assert_eq!(std::fs::read_dir(fixture.dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn uploads_are_immutable() {
        let fixture = fixture();
        let (result, claims) = issue(&fixture, image_input("shot.png", 5)).await;
        fixture
            .uploads
            .store_upload_bytes(&claims, b"hello")
            .await
            .unwrap();

        // The same bytes again are accepted, so a retried request succeeds.
        fixture
            .uploads
            .store_upload_bytes(&claims, b"hello")
            .await
            .unwrap();

        let error = fixture
            .uploads
            .store_upload_bytes(&claims, b"HELLO")
            .await
            .unwrap_err();
        assert_eq!(
            (error.status, error.detail.as_str()),
            (409, "Attachment already uploaded.")
        );
        let stored = fixture
            .dir
            .path()
            .join(format!("{}.png", result.attachment_id));
        assert_eq!(std::fs::read(&stored).unwrap(), b"hello");
        assert_eq!(std::fs::read_dir(fixture.dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_different_size_at_the_destination_is_a_conflict() {
        let fixture = fixture();
        let (result, claims) = issue(&fixture, image_input("shot.png", 5)).await;
        let stored = fixture
            .dir
            .path()
            .join(format!("{}.png", result.attachment_id));
        std::fs::write(&stored, b"longer contents").unwrap();
        let error = fixture
            .uploads
            .store_upload_bytes(&claims, b"hello")
            .await
            .unwrap_err();
        assert_eq!(error.status, 409);
        assert_eq!(std::fs::read(&stored).unwrap(), b"longer contents");
    }

    #[tokio::test]
    async fn exclusive_publish_falls_back_to_copy_and_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        std::fs::write(&source, b"new").unwrap();
        assert!(publish_exclusive(&source, &destination).await.unwrap());
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");

        // The published file is a link to the source, so replace the source rather than rewrite it.
        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, b"newer").unwrap();
        assert!(!publish_exclusive(&source, &destination).await.unwrap());
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");

        // A missing source cannot be linked; the copy fallback reports the failure and leaves
        // nothing behind.
        let other = dir.path().join("other");
        assert!(publish_exclusive(&dir.path().join("missing"), &other)
            .await
            .is_err());
        assert!(!other.exists());
    }

    #[tokio::test]
    async fn deletes_only_pending_uploads_with_their_sidecar() {
        let fixture = fixture();
        let (result, claims) = issue(
            &fixture,
            file_input("notes.docx", "application/octet-stream", 5),
        )
        .await;
        fixture
            .uploads
            .store_upload_bytes(&claims, b"hello")
            .await
            .unwrap();
        let stored = fixture
            .dir
            .path()
            .join(format!("{}.docx", result.attachment_id));
        assert!(sidecar_path(&stored).exists());

        let claimed = "thread-1-123e4567-e89b-12d3-a456-426614174000";
        let claimed_path = fixture.dir.path().join(format!("{claimed}.png"));
        std::fs::write(&claimed_path, b"x").unwrap();

        fixture.uploads.delete_pending_attachment(claimed).await;
        fixture
            .uploads
            .delete_pending_attachment("../../etc/passwd")
            .await;
        assert!(claimed_path.exists());

        fixture
            .uploads
            .delete_pending_attachment(&result.attachment_id)
            .await;
        assert!(!stored.exists());
        assert!(!sidecar_path(&stored).exists());
        // Deleting again is a no-op.
        fixture
            .uploads
            .delete_pending_attachment(&result.attachment_id)
            .await;
    }

    #[tokio::test]
    async fn sweeps_stale_uploads_at_most_once_per_interval() {
        let fixture = fixture();
        fixture.clock.set(crate::clock::SystemClock.now_ms());
        let stale = fixture
            .dir
            .path()
            .join("pending-123e4567-e89b-12d3-a456-426614174000.png");
        std::fs::write(&stale, b"x").unwrap();

        // First issue sweeps, but the file is fresh.
        issue(&fixture, image_input("a.png", 1)).await;
        assert!(stale.exists());

        // A day later, but within the sweep interval of the last sweep: not swept.
        let day = 24 * 60 * 60 * 1000 + 60_000;
        fixture.uploads.last_pending_sweep.lock().unwrap().insert(
            fixture.dir.path().to_path_buf(),
            fixture.clock.now_ms() + day - 1000,
        );
        fixture.clock.advance(day);
        issue(&fixture, image_input("a.png", 1)).await;
        assert!(stale.exists());

        fixture.clock.advance(PENDING_ATTACHMENT_SWEEP_INTERVAL_MS);
        issue(&fixture, image_input("a.png", 1)).await;
        assert!(!stale.exists());
    }

    #[test]
    fn content_length_must_match_when_present() {
        let claims = AttachmentUploadClaims {
            version: ClaimsVersion,
            kind: UploadClaimsKind::AttachmentUpload,
            r#type: AttachmentUploadType::Image,
            attachment_id: "x".into(),
            name: "a.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 42,
            expires_at: 0,
        };
        assert!(AttachmentUploads::content_length_matches(&claims, None));
        assert!(AttachmentUploads::content_length_matches(
            &claims,
            Some("42")
        ));
        assert!(!AttachmentUploads::content_length_matches(
            &claims,
            Some("41")
        ));
        assert!(!AttachmentUploads::content_length_matches(
            &claims,
            Some("4.2e1x")
        ));
        assert!(!AttachmentUploads::content_length_matches(
            &claims,
            Some("")
        ));
    }
}
