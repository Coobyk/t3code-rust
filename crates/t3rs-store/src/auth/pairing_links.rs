//! Pairing links: single-use credentials that bootstrap an authenticated session.

use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;
use t3rs_contracts::{AuthClientMetadata, AuthEnvironmentScope};

use crate::error::{ErrorCorrelation, StoreError, StoreResult};
use crate::time::{decode_iso, decode_optional_iso, format_iso};

/// These subjects are reserved for one kind and level of MCP authorization.
/// Keep peer-link subjects under the same prefix so older servers refuse them too.
pub const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
pub const PEER_LINK_PAIRING_SUBJECT_PREFIX: &str = "mcp-approval:peer-link:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingLinkMethod {
    DesktopBootstrap,
    OneTimeToken,
}

impl PairingLinkMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DesktopBootstrap => "desktop-bootstrap",
            Self::OneTimeToken => "one-time-token",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PairingLinkRecord {
    pub id: String,
    pub credential: String,
    pub method: PairingLinkMethod,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub subject: String,
    pub label: Option<String>,
    pub proof_key_thumbprint: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub consumed_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// Spendable only once `proof_key_thumbprint` is a trusted T3 Connect device.
    pub requires_connect_approval: bool,
    pub connect_approved: bool,
    pub requested_client: Option<AuthClientMetadata>,
}

#[derive(Debug, Clone)]
pub struct CreatePairingLink<'a> {
    pub id: &'a str,
    pub credential: &'a str,
    pub method: PairingLinkMethod,
    pub scopes: &'a [AuthEnvironmentScope],
    pub subject: &'a str,
    pub label: Option<&'a str>,
    pub proof_key_thumbprint: Option<&'a str>,
    pub requires_connect_approval: bool,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ConsumePairingLink<'a> {
    pub credential: &'a str,
    pub proof_key_thumbprint: Option<&'a str>,
    /// When set, the link must grant at least one of these.
    pub requested_scopes: Option<&'a [AuthEnvironmentScope]>,
    /// The link must grant every one of these.
    pub required_scopes: &'a [AuthEnvironmentScope],
    /// Allow a purpose-bound code only when its subject matches the request.
    pub allowed_subject: Option<&'a str>,
    pub consumed_at: DateTime<Utc>,
    pub now: DateTime<Utc>,
}

/// Unspent links bound to `proof_key_thumbprint`, or with `keep_proof_key_thumbprint` every other
/// bound one. `include_unbound` adds the links no key is bound to: pairing and approval codes.
#[derive(Debug, Clone)]
pub struct RevokeUnspentByProofKey<'a> {
    pub proof_key_thumbprint: Option<&'a str>,
    pub keep_proof_key_thumbprint: Option<&'a str>,
    pub include_unbound: bool,
    pub revoked_at: DateTime<Utc>,
}

const COLUMNS: &str = "
    id, credential, method, scopes, subject, label, proof_key_thumbprint, created_at, expires_at,
    consumed_at, revoked_at, requires_connect_approval,
    EXISTS (
      SELECT 1 FROM auth_connect_devices
      WHERE auth_connect_devices.proof_key_thumbprint = auth_pairing_links.proof_key_thumbprint
    ) AS connect_approved,
    requested_client_json";

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    credential: String,
    method: String,
    scopes: String,
    subject: String,
    label: Option<String>,
    proof_key_thumbprint: Option<String>,
    created_at: String,
    expires_at: String,
    consumed_at: Option<String>,
    revoked_at: Option<String>,
    requires_connect_approval: i64,
    connect_approved: i64,
    requested_client_json: Option<String>,
}

fn flag(value: i64, operation: &str, field: &str) -> StoreResult<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(StoreError::decode(
            operation,
            format!("{field} is not 0 or 1"),
        )),
    }
}

fn decode_row(row: Row, operation: &str) -> StoreResult<PairingLinkRecord> {
    let id = row.id.clone();
    let decode = move || -> StoreResult<PairingLinkRecord> {
        Ok(PairingLinkRecord {
            method: match row.method.as_str() {
                "desktop-bootstrap" => PairingLinkMethod::DesktopBootstrap,
                "one-time-token" => PairingLinkMethod::OneTimeToken,
                _ => return Err(StoreError::decode(operation, "unknown method")),
            },
            scopes: serde_json::from_str(&row.scopes)
                .map_err(|error| StoreError::decode_json(operation, &error))?,
            created_at: decode_iso(&row.created_at, operation, "createdAt")?,
            expires_at: decode_iso(&row.expires_at, operation, "expiresAt")?,
            consumed_at: decode_optional_iso(row.consumed_at.as_deref(), operation, "consumedAt")?,
            revoked_at: decode_optional_iso(row.revoked_at.as_deref(), operation, "revokedAt")?,
            requires_connect_approval: flag(
                row.requires_connect_approval,
                operation,
                "requiresConnectApproval",
            )?,
            connect_approved: flag(row.connect_approved, operation, "connectApproved")?,
            requested_client: row
                .requested_client_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| StoreError::decode_json(operation, &error))?,
            id: row.id,
            credential: row.credential,
            subject: row.subject,
            label: row.label,
            proof_key_thumbprint: row.proof_key_thumbprint,
        })
    };
    decode().map_err(|error| error.with_correlation(ErrorCorrelation::PairingLinkId(id)))
}

fn decode_optional(row: Option<Row>, operation: &str) -> StoreResult<Option<PairingLinkRecord>> {
    row.map(|row| decode_row(row, operation)).transpose()
}

fn scopes_json(scopes: &[AuthEnvironmentScope], operation: &str) -> StoreResult<String> {
    serde_json::to_string(scopes).map_err(|error| StoreError::decode_json(operation, &error))
}

fn sql_error(operation: &'static str, id: Option<&str>) -> impl FnOnce(sqlx::Error) -> StoreError {
    let correlation = id.map(|id| ErrorCorrelation::PairingLinkId(id.to_owned()));
    move |source| {
        let error = StoreError::sql(operation, source);
        match correlation {
            Some(correlation) => error.with_correlation(correlation),
            None => error,
        }
    }
}

pub async fn create(conn: &mut SqliteConnection, input: &CreatePairingLink<'_>) -> StoreResult<()> {
    let scopes = scopes_json(
        input.scopes,
        "AuthPairingLinkRepository.create:encodeRequest",
    )
    .map_err(|error| {
        error.with_correlation(ErrorCorrelation::PairingLinkId(input.id.to_owned()))
    })?;
    sqlx::query(
        "INSERT INTO auth_pairing_links (
           id, credential, method, scopes, subject, label, proof_key_thumbprint,
           requires_connect_approval, created_at, expires_at, consumed_at, revoked_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, NULL)",
    )
    .bind(input.id)
    .bind(input.credential)
    .bind(input.method.as_str())
    .bind(scopes)
    .bind(input.subject)
    .bind(input.label)
    .bind(input.proof_key_thumbprint)
    .bind(i64::from(input.requires_connect_approval))
    .bind(format_iso(input.created_at))
    .bind(format_iso(input.expires_at))
    .execute(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthPairingLinkRepository.create:query",
        Some(input.id),
    ))?;
    Ok(())
}

/// Spends the link in one statement, so two racing requests cannot both win. Every condition
/// (expiry, proof key, connect approval, subject, scopes) is checked by that statement.
pub async fn consume_available(
    conn: &mut SqliteConnection,
    input: &ConsumePairingLink<'_>,
) -> StoreResult<Option<PairingLinkRecord>> {
    const DECODE: &str = "AuthPairingLinkRepository.consumeAvailable:decodeRow";
    let requested = scopes_json(input.requested_scopes.unwrap_or(&[]), DECODE)?;
    let required = scopes_json(input.required_scopes, DECODE)?;
    let sql = format!(
        "UPDATE auth_pairing_links
         SET consumed_at = ?1
         WHERE credential = ?2
           AND revoked_at IS NULL
           AND consumed_at IS NULL
           AND expires_at > ?3
           AND (subject NOT LIKE ?4 OR subject = ?5)
           AND (proof_key_thumbprint IS NULL OR proof_key_thumbprint = ?6)
           AND (
             requires_connect_approval = 0
             OR proof_key_thumbprint IN (SELECT proof_key_thumbprint FROM auth_connect_devices)
           )
           AND (?7 OR EXISTS (
             SELECT 1
             FROM json_each(?8) AS requested
             WHERE requested.value IN (SELECT value FROM json_each(auth_pairing_links.scopes))
           ))
           AND NOT EXISTS (
             SELECT 1
             FROM json_each(?9) AS required
             WHERE required.value NOT IN (SELECT value FROM json_each(auth_pairing_links.scopes))
           )
         RETURNING {COLUMNS}"
    );
    let row: Option<Row> = sqlx::query_as(&sql)
        .bind(format_iso(input.consumed_at))
        .bind(input.credential)
        .bind(format_iso(input.now))
        .bind(format!("{MCP_APPROVAL_SUBJECT_PREFIX}%"))
        .bind(input.allowed_subject)
        .bind(input.proof_key_thumbprint)
        .bind(i64::from(input.requested_scopes.is_none()))
        .bind(requested)
        .bind(required)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql_error(
            "AuthPairingLinkRepository.consumeAvailable:query",
            None,
        ))?;
    decode_optional(row, DECODE)
}

pub async fn list_active(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
) -> StoreResult<Vec<PairingLinkRecord>> {
    let sql = format!(
        "SELECT {COLUMNS}
         FROM auth_pairing_links
         WHERE revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?1
         ORDER BY created_at DESC, id DESC"
    );
    let rows: Vec<Row> = sqlx::query_as(&sql)
        .bind(format_iso(now))
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_error(
            "AuthPairingLinkRepository.listActive:query",
            None,
        ))?;
    rows.into_iter()
        .map(|row| decode_row(row, "AuthPairingLinkRepository.listActive:decodeRows"))
        .collect()
}

/// Revokes an unspent link. Returns whether a link was revoked.
pub async fn revoke(
    conn: &mut SqliteConnection,
    id: &str,
    revoked_at: DateTime<Utc>,
) -> StoreResult<bool> {
    // Revoking a waiting approval request is a denial; see `find_pending_connect`. An approved
    // request is answered; denying it now would leave the device trusted.
    let rows = sqlx::query(
        "UPDATE auth_pairing_links
         SET revoked_at = ?1, connect_denied = requires_connect_approval
         WHERE id = ?2
           AND revoked_at IS NULL
           AND consumed_at IS NULL
           AND NOT (
             requires_connect_approval = 1
             AND proof_key_thumbprint IN (SELECT proof_key_thumbprint FROM auth_connect_devices)
           )
         RETURNING id",
    )
    .bind(format_iso(revoked_at))
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthPairingLinkRepository.revoke:query",
        Some(id),
    ))?;
    Ok(!rows.is_empty())
}

pub async fn get_by_credential(
    conn: &mut SqliteConnection,
    credential: &str,
) -> StoreResult<Option<PairingLinkRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM auth_pairing_links WHERE credential = ?1");
    let row: Option<Row> = sqlx::query_as(&sql)
        .bind(credential)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql_error(
            "AuthPairingLinkRepository.getByCredential:query",
            None,
        ))?;
    decode_optional(row, "AuthPairingLinkRepository.getByCredential:decodeRow")
}

pub async fn get_active_by_id(
    conn: &mut SqliteConnection,
    id: &str,
    now: DateTime<Utc>,
) -> StoreResult<Option<PairingLinkRecord>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM auth_pairing_links
         WHERE id = ?1 AND revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?2"
    );
    let row: Option<Row> = sqlx::query_as(&sql)
        .bind(id)
        .bind(format_iso(now))
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql_error(
            "AuthPairingLinkRepository.getActiveById:query",
            Some(id),
        ))?;
    decode_optional(row, "AuthPairingLinkRepository.getActiveById:decodeRow")
}

/// The device's open or denied request, so its retries do not stack up or re-prompt.
pub async fn find_pending_connect(
    conn: &mut SqliteConnection,
    proof_key_thumbprint: &str,
    now: DateTime<Utc>,
) -> StoreResult<Option<PairingLinkRecord>> {
    // A denied request stays the device's answer until it expires, so retries get a dead
    // credential back instead of prompting the approver again.
    let sql = format!(
        "SELECT {COLUMNS} FROM auth_pairing_links
         WHERE proof_key_thumbprint = ?1
           AND requires_connect_approval = 1
           AND (revoked_at IS NULL OR connect_denied = 1)
           AND consumed_at IS NULL
           AND expires_at > ?2
         ORDER BY created_at DESC, id DESC
         LIMIT 1"
    );
    let row: Option<Row> = sqlx::query_as(&sql)
        .bind(proof_key_thumbprint)
        .bind(format_iso(now))
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql_error(
            "AuthPairingLinkRepository.findPendingConnect:query",
            None,
        ))?;
    decode_optional(
        row,
        "AuthPairingLinkRepository.findPendingConnect:decodeRow",
    )
}

/// Keeps the first description a device gave, so it cannot be swapped while someone decides.
/// Returns whether this call recorded it.
pub async fn record_connect_request_client(
    conn: &mut SqliteConnection,
    id: &str,
    client: &AuthClientMetadata,
) -> StoreResult<bool> {
    let client = serde_json::to_string(client).map_err(|error| {
        StoreError::decode_json(
            "AuthPairingLinkRepository.recordConnectRequestClient:encodeRequest",
            &error,
        )
        .with_correlation(ErrorCorrelation::PairingLinkId(id.to_owned()))
    })?;
    let rows = sqlx::query(
        "UPDATE auth_pairing_links
         SET requested_client_json = ?1
         WHERE id = ?2 AND requires_connect_approval = 1 AND requested_client_json IS NULL
         RETURNING id",
    )
    .bind(client)
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthPairingLinkRepository.recordConnectRequestClient:query",
        Some(id),
    ))?;
    Ok(!rows.is_empty())
}

/// Revokes unspent links by proof key and returns the revoked ids.
pub async fn revoke_unspent_by_proof_key(
    conn: &mut SqliteConnection,
    input: &RevokeUnspentByProofKey<'_>,
) -> StoreResult<Vec<String>> {
    // Only T3 Connect mints bind a proof key, so bound links are that key's connect credentials.
    sqlx::query_scalar(
        "UPDATE auth_pairing_links
         SET revoked_at = ?1
         WHERE revoked_at IS NULL
           AND consumed_at IS NULL
           AND (
             (
               proof_key_thumbprint IS NOT NULL
               AND (?2 IS NULL OR proof_key_thumbprint = ?2)
               AND proof_key_thumbprint IS NOT ?3
             )
             OR (proof_key_thumbprint IS NULL AND ?4 = 1)
           )
         RETURNING id",
    )
    .bind(format_iso(input.revoked_at))
    .bind(input.proof_key_thumbprint)
    .bind(input.keep_proof_key_thumbprint)
    .bind(i64::from(input.include_unbound))
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthPairingLinkRepository.revokeUnspentByProofKey:query",
        None,
    ))
}
