//! Persistence error taxonomy.
//!
//! Diagnostics never carry rejected payloads: SQL failures report only the
//! normalized driver condition and decode failures only a short issue summary.

use std::fmt;

/// Identifies the record a failed repository operation was acting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorCorrelation {
    SessionId(String),
    CurrentSessionId(String),
    PairingLinkId(String),
    ThreadId(String),
}

/// Why the migrator refused to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationErrorKind {
    BadState,
    Failed,
    Locked,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{}", sql_message(.operation, .detail.as_deref()))]
    Sql {
        operation: String,
        detail: Option<String>,
        correlation: Option<ErrorCorrelation>,
        #[source]
        source: Option<sqlx::Error>,
    },
    #[error("Decode error in {operation}: {issue}")]
    Decode {
        operation: String,
        issue: String,
        correlation: Option<ErrorCorrelation>,
    },
    #[error("{message}")]
    Migration {
        kind: MigrationErrorKind,
        message: String,
    },
    #[error("{message}")]
    DamagedDatabase {
        message: String,
        #[source]
        source: sqlx::Error,
    },
    #[error("Could not copy the V1 database at {source_path} to {destination_path}. The V1 database has not been migrated.")]
    V2DatabaseImport {
        source_path: String,
        destination_path: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

pub type StoreResult<T> = Result<T, StoreError>;

fn sql_message(operation: &str, detail: Option<&str>) -> String {
    match detail {
        Some(detail) => format!("SQL error in {operation}: {detail}"),
        None => format!("SQL error in {operation}"),
    }
}

/// `SQLITE(<code>) <message>` for driver errors; nothing for anything else.
pub fn sqlite_condition(error: &sqlx::Error) -> Option<String> {
    let database = error.as_database_error()?;
    let code = database.code()?;
    Some(format!("SQLITE({code}) {}", database.message()))
}

/// The primary SQLite result code (low byte of the extended code), when the driver reported one.
pub fn sqlite_primary_code(error: &sqlx::Error) -> Option<i64> {
    let code = error.as_database_error()?.code()?;
    code.parse::<i64>().ok().map(|code| code & 0xff)
}

impl StoreError {
    pub fn sql(operation: impl Into<String>, source: sqlx::Error) -> Self {
        Self::Sql {
            operation: operation.into(),
            detail: sqlite_condition(&source),
            correlation: None,
            source: Some(source),
        }
    }

    pub fn sql_detail(operation: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Sql {
            operation: operation.into(),
            detail: Some(detail.into()),
            correlation: None,
            source: None,
        }
    }

    pub fn decode(operation: impl Into<String>, issue: impl fmt::Display) -> Self {
        Self::Decode {
            operation: operation.into(),
            issue: issue.to_string(),
            correlation: None,
        }
    }

    /// Decode failure for a JSON column. Only the error category and position are kept so the
    /// stored payload never reaches logs.
    pub fn decode_json(operation: impl Into<String>, error: &serde_json::Error) -> Self {
        Self::decode(
            operation,
            format!(
                "{:?}(line {}, column {})",
                error.classify(),
                error.line(),
                error.column()
            ),
        )
    }

    pub fn migration(kind: MigrationErrorKind, message: impl Into<String>) -> Self {
        Self::Migration {
            kind,
            message: message.into(),
        }
    }

    pub fn with_correlation(mut self, value: ErrorCorrelation) -> Self {
        match &mut self {
            Self::Sql { correlation, .. } | Self::Decode { correlation, .. } => {
                *correlation = Some(value);
            }
            _ => {}
        }
        self
    }

    pub fn correlation(&self) -> Option<&ErrorCorrelation> {
        match self {
            Self::Sql { correlation, .. } | Self::Decode { correlation, .. } => {
                correlation.as_ref()
            }
            _ => None,
        }
    }

    /// True for a SQLite constraint violation (primary code 19).
    pub fn is_constraint_violation(&self) -> bool {
        matches!(self, Self::Sql { source: Some(source), .. } if sqlite_primary_code(source) == Some(19))
    }
}

/// Adapter for `map_err`: `query.execute(..).await.map_err(sql_error("Repo.op"))`.
pub fn sql_error(operation: &'static str) -> impl FnOnce(sqlx::Error) -> StoreError {
    move |source| StoreError::sql(operation, source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_message_includes_detail_only_when_known() {
        assert_eq!(
            StoreError::sql_detail("Repo.op", "SQLITE(19) constraint failed").to_string(),
            "SQL error in Repo.op: SQLITE(19) constraint failed"
        );
        let plain = StoreError::Sql {
            operation: "Repo.op".into(),
            detail: None,
            correlation: None,
            source: None,
        };
        assert_eq!(plain.to_string(), "SQL error in Repo.op");
    }

    #[test]
    fn decode_json_never_echoes_the_payload() {
        let error = serde_json::from_str::<u32>("\"secret-token\"").unwrap_err();
        let message = StoreError::decode_json("Repo.decode", &error).to_string();
        assert!(message.starts_with("Decode error in Repo.decode: "));
        assert!(!message.contains("secret-token"));
    }

    #[test]
    fn correlation_attaches_to_repository_errors() {
        let error = StoreError::decode("op", "Missing")
            .with_correlation(ErrorCorrelation::ThreadId("t1".into()));
        assert_eq!(
            error.correlation(),
            Some(&ErrorCorrelation::ThreadId("t1".into()))
        );
    }
}
