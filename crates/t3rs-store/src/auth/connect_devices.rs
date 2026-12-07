//! T3 Connect device keys this environment lets in without asking. A key leaves when revoked.

use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;
use t3rs_contracts::AuthClientMetadata;

use crate::error::{sql_error, StoreError, StoreResult};
use crate::time::{decode_iso, format_iso};

#[derive(Debug, Clone, PartialEq)]
pub struct ConnectDeviceRecord {
    pub proof_key_thumbprint: String,
    pub client: Option<AuthClientMetadata>,
    pub approved_at: DateTime<Utc>,
}

/// Adds the key, or refreshes how an already trusted key describes itself. A trusted key keeps
/// its original approval time, and keeps its description when `client` is `None`.
pub async fn trust(
    conn: &mut SqliteConnection,
    proof_key_thumbprint: &str,
    client: Option<&AuthClientMetadata>,
    approved_at: DateTime<Utc>,
) -> StoreResult<()> {
    let client = client
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| {
            StoreError::decode_json("AuthConnectDeviceRepository.trust:encodeRequest", &error)
        })?;
    sqlx::query(
        "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (proof_key_thumbprint) DO UPDATE
           SET client_json = COALESCE(excluded.client_json, auth_connect_devices.client_json)",
    )
    .bind(proof_key_thumbprint)
    .bind(client)
    .bind(format_iso(approved_at))
    .execute(&mut *conn)
    .await
    .map_err(sql_error("AuthConnectDeviceRepository.trust:query"))?;
    Ok(())
}

pub async fn is_trusted(
    conn: &mut SqliteConnection,
    proof_key_thumbprint: &str,
) -> StoreResult<bool> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT proof_key_thumbprint FROM auth_connect_devices WHERE proof_key_thumbprint = ?1",
    )
    .bind(proof_key_thumbprint)
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql_error("AuthConnectDeviceRepository.isTrusted:query"))?;
    Ok(row.is_some())
}

/// Trusted devices, most recently approved first.
pub async fn list(conn: &mut SqliteConnection) -> StoreResult<Vec<ConnectDeviceRecord>> {
    const DECODE: &str = "AuthConnectDeviceRepository.list:decodeRows";
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT proof_key_thumbprint, client_json, approved_at
         FROM auth_connect_devices
         ORDER BY approved_at DESC, proof_key_thumbprint",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error("AuthConnectDeviceRepository.list:query"))?;
    rows.into_iter()
        .map(|(proof_key_thumbprint, client, approved_at)| {
            Ok(ConnectDeviceRecord {
                proof_key_thumbprint,
                client: client
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|error| StoreError::decode_json(DECODE, &error))?,
                approved_at: decode_iso(&approved_at, DECODE, "approvedAt")?,
            })
        })
        .collect()
}

/// Returns whether the key was trusted.
pub async fn remove(conn: &mut SqliteConnection, proof_key_thumbprint: &str) -> StoreResult<bool> {
    let result = sqlx::query("DELETE FROM auth_connect_devices WHERE proof_key_thumbprint = ?1")
        .bind(proof_key_thumbprint)
        .execute(&mut *conn)
        .await
        .map_err(sql_error("AuthConnectDeviceRepository.remove:query"))?;
    Ok(result.rows_affected() > 0)
}

/// Removes every trusted key except `keep` (all of them when `None`). Returns how many left.
pub async fn remove_all_except(
    conn: &mut SqliteConnection,
    keep_proof_key_thumbprint: Option<&str>,
) -> StoreResult<u64> {
    let result =
        sqlx::query("DELETE FROM auth_connect_devices WHERE proof_key_thumbprint IS NOT ?1")
            .bind(keep_proof_key_thumbprint)
            .execute(&mut *conn)
            .await
            .map_err(sql_error(
                "AuthConnectDeviceRepository.removeAllExcept:query",
            ))?;
    Ok(result.rows_affected())
}
