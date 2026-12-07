//! Per-viewer "files viewed" marks and cached review guides for pull requests.

use sqlx::{Connection, SqliteConnection};
use t3rs_contracts::{PullRequestReviewGuide, ThreadPullRequestKey};

use crate::error::{sql_error, StoreError, StoreResult};

const MAX_FILES_VIEWED_ROWS: usize = 500;

/// One viewer's marks on one pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesViewedScope<'a> {
    /// The source control provider kind, as on the wire.
    pub provider: &'a str,
    pub host: &'a str,
    pub repository: &'a str,
    pub number: i64,
    pub viewer: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileViewedMark {
    pub path: String,
    /// Empty means the host confirms deletion; `None` means no baseline, so the mark stays
    /// cleared until replaced.
    pub revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileViewedChange {
    pub mark: FileViewedMark,
    pub viewed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesViewedPage {
    pub files: Vec<FileViewedMark>,
    /// More than 500 marks exist; `files` holds the first 500 by path.
    pub truncated: bool,
}

pub async fn list_files_viewed(
    conn: &mut SqliteConnection,
    scope: &FilesViewedScope<'_>,
) -> StoreResult<FilesViewedPage> {
    let mut rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT path, revision
         FROM pull_request_files_viewed
         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND number = ?4 AND viewer = ?5
         ORDER BY path
         LIMIT ?6",
    )
    .bind(scope.provider)
    .bind(scope.host)
    .bind(scope.repository)
    .bind(scope.number)
    .bind(scope.viewer)
    .bind(MAX_FILES_VIEWED_ROWS as i64 + 1)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error("listPullRequestFilesViewed"))?;
    let truncated = rows.len() > MAX_FILES_VIEWED_ROWS;
    rows.truncate(MAX_FILES_VIEWED_ROWS);
    let files = rows
        .into_iter()
        .map(|(path, revision)| FileViewedMark { path, revision })
        .collect();
    Ok(FilesViewedPage { files, truncated })
}

/// Applies every change in one transaction; `viewed_at` is an ISO instant.
pub async fn set_files_viewed(
    conn: &mut SqliteConnection,
    scope: &FilesViewedScope<'_>,
    files: &[FileViewedChange],
    viewed_at: &str,
) -> StoreResult<()> {
    const OPERATION: &str = "setPullRequestFilesViewed";
    let mut tx = conn.begin().await.map_err(sql_error(OPERATION))?;
    for file in files {
        let sql = if file.viewed {
            "INSERT INTO pull_request_files_viewed (
               provider, host, repository, number, viewer, path, revision, viewed_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (provider, host, repository, number, viewer, path)
             DO UPDATE SET revision = excluded.revision, viewed_at = excluded.viewed_at"
        } else {
            "DELETE FROM pull_request_files_viewed
             WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND number = ?4
               AND viewer = ?5 AND path = ?6"
        };
        let mut query = sqlx::query(sql)
            .bind(scope.provider)
            .bind(scope.host)
            .bind(scope.repository)
            .bind(scope.number)
            .bind(scope.viewer)
            .bind(&file.mark.path);
        if file.viewed {
            query = query.bind(&file.mark.revision).bind(viewed_at);
        }
        query
            .execute(&mut *tx)
            .await
            .map_err(sql_error(OPERATION))?;
    }
    tx.commit().await.map_err(sql_error(OPERATION))
}

pub async fn get_review_guide(
    conn: &mut SqliteConnection,
    key: &ThreadPullRequestKey,
) -> StoreResult<Option<PullRequestReviewGuide>> {
    let guide: Option<String> = sqlx::query_scalar(
        "SELECT guide_json FROM pull_request_review_guides
         WHERE host = ?1 AND repository = ?2 AND number = ?3",
    )
    .bind(&key.host)
    .bind(&key.repository)
    .bind(key.number as i64)
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql_error("getPullRequestReviewGuide"))?;
    guide
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| StoreError::decode_json("PullRequestReviewGuide", &error))
}

pub async fn put_review_guide(
    conn: &mut SqliteConnection,
    key: &ThreadPullRequestKey,
    guide: &PullRequestReviewGuide,
) -> StoreResult<()> {
    let guide = serde_json::to_string(guide)
        .map_err(|error| StoreError::decode_json("PullRequestReviewGuide", &error))?;
    sqlx::query(
        "INSERT INTO pull_request_review_guides (host, repository, number, guide_json)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (host, repository, number) DO UPDATE SET guide_json = excluded.guide_json",
    )
    .bind(&key.host)
    .bind(&key.repository)
    .bind(key.number as i64)
    .bind(guide)
    .execute(&mut *conn)
    .await
    .map_err(sql_error("putPullRequestReviewGuide"))?;
    Ok(())
}
