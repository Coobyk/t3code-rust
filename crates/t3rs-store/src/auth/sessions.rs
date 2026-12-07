//! Authenticated sessions.

use chrono::{DateTime, Utc};
use sqlx::{Connection, SqliteConnection};
use t3rs_contracts::{AuthClientMetadataDeviceType, AuthEnvironmentScope, ServerAuthSessionMethod};

use crate::error::{ErrorCorrelation, StoreError, StoreResult};
use crate::time::{decode_iso, decode_optional_iso, format_iso};

#[derive(Debug, Clone, PartialEq)]
pub struct SessionClientMetadata {
    pub label: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub device_type: AuthClientMetadataDeviceType,
    pub os: Option<String>,
    pub browser: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRecord {
    pub session_id: String,
    pub subject: String,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub method: ServerAuthSessionMethod,
    pub client: SessionClientMetadata,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub last_connected_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateSession {
    pub session_id: String,
    pub subject: String,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub method: ServerAuthSessionMethod,
    pub client: SessionClientMetadata,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub proof_key_thumbprint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExtendSession<'a> {
    pub session_id: &'a str,
    pub expires_at: DateTime<Utc>,
    pub now: DateTime<Utc>,
    /// When set, only a row whose expiry is at or before this is moved.
    pub only_if_expires_by: Option<DateTime<Utc>>,
}

const COLUMNS: &str = "session_id, subject, scopes, method, client_label, client_ip_address,
    client_user_agent, client_device_type, client_os, client_browser, issued_at, expires_at,
    last_connected_at, revoked_at";

#[derive(sqlx::FromRow)]
struct Row {
    session_id: String,
    subject: String,
    scopes: String,
    method: String,
    client_label: Option<String>,
    client_ip_address: Option<String>,
    client_user_agent: Option<String>,
    client_device_type: String,
    client_os: Option<String>,
    client_browser: Option<String>,
    issued_at: String,
    expires_at: String,
    last_connected_at: Option<String>,
    revoked_at: Option<String>,
}

fn session(id: &str) -> ErrorCorrelation {
    ErrorCorrelation::SessionId(id.to_owned())
}

fn sql_error(
    operation: &'static str,
    correlation: Option<ErrorCorrelation>,
) -> impl FnOnce(sqlx::Error) -> StoreError {
    move |source| {
        let error = StoreError::sql(operation, source);
        match correlation {
            Some(correlation) => error.with_correlation(correlation),
            None => error,
        }
    }
}

fn decode_row(row: Row, operation: &str) -> StoreResult<SessionRecord> {
    let id = row.session_id.clone();
    let decode = move || -> StoreResult<SessionRecord> {
        let method = ServerAuthSessionMethod::from(row.method);
        let device_type = AuthClientMetadataDeviceType::from(row.client_device_type);
        if !method.is_known() {
            return Err(StoreError::decode(operation, "unknown method"));
        }
        if !device_type.is_known() {
            return Err(StoreError::decode(operation, "unknown clientDeviceType"));
        }
        Ok(SessionRecord {
            scopes: serde_json::from_str(&row.scopes)
                .map_err(|error| StoreError::decode_json(operation, &error))?,
            method,
            client: SessionClientMetadata {
                label: row.client_label,
                ip_address: row.client_ip_address,
                user_agent: row.client_user_agent,
                device_type,
                os: row.client_os,
                browser: row.client_browser,
            },
            issued_at: decode_iso(&row.issued_at, operation, "issuedAt")?,
            expires_at: decode_iso(&row.expires_at, operation, "expiresAt")?,
            last_connected_at: decode_optional_iso(
                row.last_connected_at.as_deref(),
                operation,
                "lastConnectedAt",
            )?,
            revoked_at: decode_optional_iso(row.revoked_at.as_deref(), operation, "revokedAt")?,
            session_id: row.session_id,
            subject: row.subject,
        })
    };
    decode().map_err(|error| error.with_correlation(session(&id)))
}

async fn insert(
    conn: &mut SqliteConnection,
    input: &CreateSession,
    ignore_existing: bool,
    operation: &'static str,
    encode_operation: &'static str,
) -> StoreResult<()> {
    let scopes = serde_json::to_string(&input.scopes).map_err(|error| {
        StoreError::decode_json(encode_operation, &error)
            .with_correlation(session(&input.session_id))
    })?;
    let conflict = if ignore_existing {
        "ON CONFLICT(session_id) DO NOTHING"
    } else {
        ""
    };
    let sql = format!(
        "INSERT INTO auth_sessions (
           session_id, subject, scopes, method, client_label, client_ip_address,
           client_user_agent, client_device_type, client_os, client_browser, issued_at,
           expires_at, revoked_at, proof_key_thumbprint
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13)
         {conflict}"
    );
    sqlx::query(&sql)
        .bind(&input.session_id)
        .bind(&input.subject)
        .bind(scopes)
        .bind(input.method.as_str())
        .bind(&input.client.label)
        .bind(&input.client.ip_address)
        .bind(&input.client.user_agent)
        .bind(input.client.device_type.as_str())
        .bind(&input.client.os)
        .bind(&input.client.browser)
        .bind(format_iso(input.issued_at))
        .bind(format_iso(input.expires_at))
        .bind(&input.proof_key_thumbprint)
        .execute(&mut *conn)
        .await
        .map_err(sql_error(operation, Some(session(&input.session_id))))?;
    Ok(())
}

pub async fn create(conn: &mut SqliteConnection, input: &CreateSession) -> StoreResult<()> {
    insert(
        conn,
        input,
        false,
        "AuthSessionRepository.create:query",
        "AuthSessionRepository.create:encodeRequest",
    )
    .await
}

/// Creates the session unless its id exists; an existing row is left untouched.
pub async fn create_if_absent(
    conn: &mut SqliteConnection,
    input: &CreateSession,
) -> StoreResult<()> {
    insert(
        conn,
        input,
        true,
        "AuthSessionRepository.createIfAbsent:query",
        "AuthSessionRepository.createIfAbsent:encodeRequest",
    )
    .await
}

/// Revokes the live sessions the new one replaces and creates it, in one transaction. Without
/// `replace_session_id`, every live session of the same subject and method is replaced. Returns
/// the revoked session ids.
pub async fn create_replacing_active(
    conn: &mut SqliteConnection,
    input: &CreateSession,
    revoked_at: DateTime<Utc>,
    replace_session_id: Option<&str>,
) -> StoreResult<Vec<String>> {
    const QUERY: &str = "AuthSessionRepository.createReplacingActive:query";
    let correlate = || Some(session(&input.session_id));
    let mut tx = conn.begin().await.map_err(sql_error(QUERY, correlate()))?;
    let target = if replace_session_id.is_some() {
        "session_id = ?2"
    } else {
        "subject = ?2"
    };
    let sql = format!(
        "UPDATE auth_sessions
         SET revoked_at = ?1
         WHERE {target} AND method = ?3 AND revoked_at IS NULL AND expires_at > ?1
         RETURNING session_id"
    );
    let revoked: Vec<String> = sqlx::query_scalar(&sql)
        .bind(format_iso(revoked_at))
        .bind(replace_session_id.unwrap_or(&input.subject))
        .bind(input.method.as_str())
        .fetch_all(&mut *tx)
        .await
        .map_err(sql_error(QUERY, correlate()))?;
    insert(
        &mut tx,
        input,
        false,
        QUERY,
        "AuthSessionRepository.createReplacingActive:encodeRequest",
    )
    .await?;
    tx.commit().await.map_err(sql_error(QUERY, correlate()))?;
    Ok(revoked)
}

pub async fn get_by_id(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> StoreResult<Option<SessionRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM auth_sessions WHERE session_id = ?1");
    let row: Option<Row> = sqlx::query_as(&sql)
        .bind(session_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql_error(
            "AuthSessionRepository.getById:query",
            Some(session(session_id)),
        ))?;
    row.map(|row| decode_row(row, "AuthSessionRepository.getById:decodeRow"))
        .transpose()
}

/// Unrevoked sessions that are unexpired or currently connected, newest first.
pub async fn list_active(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
    connected_session_ids: &[String],
) -> StoreResult<Vec<SessionRecord>> {
    const DECODE: &str = "AuthSessionRepository.listActive:decodeRows";
    let connected = serde_json::to_string(connected_session_ids)
        .map_err(|error| StoreError::decode_json(DECODE, &error))?;
    let sql = format!(
        "SELECT {COLUMNS}
         FROM auth_sessions
         WHERE revoked_at IS NULL
           AND (expires_at > ?1 OR session_id IN (SELECT value FROM json_each(?2)))
         ORDER BY issued_at DESC, session_id DESC"
    );
    let rows: Vec<Row> = sqlx::query_as(&sql)
        .bind(format_iso(now))
        .bind(connected)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_error("AuthSessionRepository.listActive:query", None))?;
    rows.into_iter()
        .map(|row| decode_row(row, DECODE))
        .collect()
}

/// Returns whether a live session was revoked.
pub async fn revoke(
    conn: &mut SqliteConnection,
    session_id: &str,
    revoked_at: DateTime<Utc>,
) -> StoreResult<bool> {
    let result = sqlx::query(
        "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL",
    )
    .bind(format_iso(revoked_at))
    .bind(session_id)
    .execute(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthSessionRepository.revoke:query",
        Some(session(session_id)),
    ))?;
    Ok(result.rows_affected() > 0)
}

/// Moves a live session's expiry; false when it is revoked, expired, missing or past
/// `only_if_expires_by`.
pub async fn extend(conn: &mut SqliteConnection, input: &ExtendSession<'_>) -> StoreResult<bool> {
    let result = sqlx::query(
        "UPDATE auth_sessions
         SET expires_at = ?1
         WHERE session_id = ?2
           AND revoked_at IS NULL
           AND expires_at > ?3
           AND (?4 IS NULL OR expires_at <= ?4)",
    )
    .bind(format_iso(input.expires_at))
    .bind(input.session_id)
    .bind(format_iso(input.now))
    .bind(input.only_if_expires_by.map(format_iso))
    .execute(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthSessionRepository.extend:query",
        Some(session(input.session_id)),
    ))?;
    Ok(result.rows_affected() > 0)
}

/// Revokes every other live session and returns their ids.
pub async fn revoke_all_except(
    conn: &mut SqliteConnection,
    current_session_id: &str,
    revoked_at: DateTime<Utc>,
) -> StoreResult<Vec<String>> {
    sqlx::query_scalar(
        "UPDATE auth_sessions
         SET revoked_at = ?1
         WHERE session_id <> ?2 AND revoked_at IS NULL
         RETURNING session_id",
    )
    .bind(format_iso(revoked_at))
    .bind(current_session_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthSessionRepository.revokeAllExcept:query",
        Some(ErrorCorrelation::CurrentSessionId(
            current_session_id.to_owned(),
        )),
    ))
}

/// Records a connection; a revoked session is left untouched.
pub async fn set_last_connected_at(
    conn: &mut SqliteConnection,
    session_id: &str,
    last_connected_at: DateTime<Utc>,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE auth_sessions
         SET last_connected_at = ?1
         WHERE session_id = ?2 AND revoked_at IS NULL",
    )
    .bind(format_iso(last_connected_at))
    .bind(session_id)
    .execute(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthSessionRepository.setLastConnectedAt:query",
        Some(session(session_id)),
    ))?;
    Ok(())
}

/// The proof key the session is bound to, if it has one.
pub async fn get_proof_key_thumbprint(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> StoreResult<Option<String>> {
    sqlx::query_scalar(
        "SELECT proof_key_thumbprint FROM auth_sessions
         WHERE session_id = ?1 AND proof_key_thumbprint IS NOT NULL",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthSessionRepository.getProofKeyThumbprint:query",
        Some(session(session_id)),
    ))
}

/// Revokes every live session bound to the proof key and returns their ids.
pub async fn revoke_by_proof_key(
    conn: &mut SqliteConnection,
    proof_key_thumbprint: &str,
    revoked_at: DateTime<Utc>,
) -> StoreResult<Vec<String>> {
    sqlx::query_scalar(
        "UPDATE auth_sessions
         SET revoked_at = ?1
         WHERE proof_key_thumbprint = ?2 AND revoked_at IS NULL
         RETURNING session_id",
    )
    .bind(format_iso(revoked_at))
    .bind(proof_key_thumbprint)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error(
        "AuthSessionRepository.revokeByProofKey:query",
        None,
    ))
}
