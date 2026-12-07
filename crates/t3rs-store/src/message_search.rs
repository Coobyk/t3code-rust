//! The FTS5 message search index: its predicates, triggers and rebuild.
//!
//! Migration triggers, backfill, rebuild and scans share these predicates; a partial index or
//! trigger is only equivalent when the text is spelled the same way everywhere.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use sqlx::{Connection, SqliteConnection};

use crate::citations::assistant_citations_to_plain_text;

/// What a turn sends when the user attached files without typing anything.
pub const ATTACHMENT_ONLY_BOOTSTRAP_PROMPT: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

/// Combining accents the trigram tokenizer drops (`remove_diacritics 1`).
pub const INDEX_DROPPED_ACCENTS: &str = "\u{0300}\u{0301}\u{0302}\u{0303}\u{0304}\u{0306}\u{0307}\u{0308}\u{0309}\u{030a}\u{030b}\u{030c}\u{030f}\u{0311}\u{031b}\u{0323}\u{0324}\u{0325}\u{0326}\u{0327}\u{0328}\u{032d}\u{032e}\u{0330}\u{0331}";

// SQLite's ltrim needs the whitespace the attachment-only prompt check skips spelled out.
const BOOTSTRAP_PREFIX_WHITESPACE: &str = "\t\n\u{000b}\u{000c}\r \u{00a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

/// SQLite's trim needs the characters a JavaScript `trim` removes spelled out.
pub const JAVASCRIPT_TRIM_WHITESPACE: &str = " \t\n\r\u{000b}\u{000c}\u{00a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

/// A user message that may be a slash command, whose turns defer context to the next one. The
/// partial index on it is only used when the read spells this text the same way.
pub static DEFERRED_COMMAND_MESSAGE_CONDITION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "role = 'user' AND json_valid(payload_json) AND trim(json_extract(payload_json, '$.text'), '{JAVASCRIPT_TRIM_WHITESPACE}') GLOB '/*'"
    )
});

/// A user message that marks its run as a monitor update or a delegated-completion wake.
pub const DELEGATED_TASK_MESSAGE_CONDITION: &str =
    "role = 'user' AND json_valid(payload_json) AND (
  json_extract(payload_json, '$.notification.source.kind') = 'monitor'
  OR json_extract(payload_json, '$.delegatedCompletion') IS NOT NULL
)";

pub fn non_placeholder_message_condition(row: &str) -> String {
    format!(
        "
  CASE
    WHEN NOT json_valid({row}.payload_json) THEN NULL
    WHEN substr(json_extract({row}.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract({row}.payload_json, '$.text'), 12), '{BOOTSTRAP_PREFIX_WHITESPACE}')
    ELSE json_extract({row}.payload_json, '$.text')
  END COLLATE BINARY <> '{prompt}'
",
        prompt = ATTACHMENT_ONLY_BOOTSTRAP_PROMPT.replace('\'', "''")
    )
}

fn excluded_thread_sql(alias: &str) -> String {
    format!(
        "
  {alias}.deleted_at IS NOT NULL
  OR {alias}.archived_at IS NOT NULL
  OR (
    json_valid({alias}.payload_json) IS 1
    AND (
      json_extract({alias}.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract({alias}.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract({alias}.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type({alias}.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract({alias}.payload_json, '$.handoff.state') IS 'departed'
    )
  )
"
    )
}

/// Threads eligible for thread search (not archived, deleted, delegated, subagent, side chat,
/// workflow step, or departed).
pub fn searchable_thread_condition(alias: &str) -> String {
    format!("NOT ({})", excluded_thread_sql(alias))
}

/// Excludes attachment placeholders, generated notices, and non-searchable threads. `row` may be
/// `new` inside a trigger.
pub fn indexed_message_condition(row: &str) -> String {
    format!(
        "
  {row}.streaming = 0
  AND json_valid({row}.payload_json)
  AND (
    {row}.role = 'assistant'
    OR (
      {row}.role = 'user'
      AND COALESCE(json_extract({row}.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = {row}.thread_id
      AND ({excluded})
  )
  AND {placeholder}
",
        excluded = excluded_thread_sql("excluded_threads"),
        placeholder = non_placeholder_message_condition(row),
    )
}

// Curly apostrophes become straight, as search folds a query: iOS keyboards type "’".
fn fold_apostrophes(text: &str) -> String {
    format!("replace(replace({text}, '’', ''''), '‘', '''')")
}

fn readable_text(row: &str) -> String {
    format!("COALESCE({row}.search_text, json_extract({row}.payload_json, '$.text'))")
}

/// A message's text as it reads, for thread search.
pub fn message_search_text() -> String {
    readable_text("messages")
}

/// What the index stores for a message, so a scan matches the folded query as the index does.
fn folded_message_search_text(row: &str) -> String {
    fold_apostrophes(&readable_text(row))
}

/// The folded text without the separate accents the index drops, so a scan's substring filters
/// read "resume" in "re\u{301}sume\u{301}" as the index does.
pub fn unaccented_message_search_text() -> String {
    let text = fold_apostrophes(&readable_text("messages"));
    let stripped = INDEX_DROPPED_ACCENTS
        .chars()
        .fold(text.clone(), |inner, accent| {
            format!("replace({inner}, '{accent}', '')")
        });
    format!("CASE WHEN {text} GLOB '*[{INDEX_DROPPED_ACCENTS}]*' THEN {stripped} ELSE {text} END")
}

/// A message's stored text with apostrophes folded: what the index held before migration 81.
pub fn indexed_message_text(payload: &str) -> String {
    fold_apostrophes(&format!("json_extract({payload}, '$.text')"))
}

// A file mention stores `__init__.py` as `[\_\_init\_\_.py](...)`; the index holds the label as
// it reads. A label may hold balanced brackets, an address balanced or escaped parentheses or
// spaces inside <...>, and either address may carry a "title".
static MARKDOWN_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(!?\[)((?:[^\[\]\n]|\[[^\[\]\n]*\])*)(\]\((?:<(?:\\.|[^<>\\\n])*>|(?:\\\S|[^()\s\\]|\([^()\s]*\))*)(?:[ \t]+(?:"[^"\n]*"|'[^'\n]*'|\((?:\\.|[^()\\\n])*\)))?[ \t]*\))"#,
    )
    .expect("static pattern compiles")
});
static LABEL_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\([\\*_~&])|&#9(1|3);").expect("static pattern compiles"));

/// What `search_text` holds for a message: its text as it reads, a quote's percent-encoded link
/// replaced by its words and comment. `None` when that is the stored text, so most messages store
/// nothing extra.
pub fn readable_search_text(text: &str) -> Option<String> {
    let plain = assistant_citations_to_plain_text(text);
    let readable = MARKDOWN_LINK.replace_all(&plain, |link: &Captures<'_>| {
        let label = &link[2];
        let decoded = LABEL_ESCAPE.replace_all(label, |escape: &Captures<'_>| {
            match (escape.get(1), escape.get(2)) {
                (Some(escaped), _) => escaped.as_str().to_owned(),
                (None, Some(code)) if code.as_str() == "1" => "[".to_owned(),
                _ => "]".to_owned(),
            }
        });
        if decoded == label {
            link[0].to_owned()
        } else {
            decoded.into_owned()
        }
    });
    (readable != text).then(|| readable.into_owned())
}

use crate::migrations::exec;

/// Whether the search index exists. Databases from before migration 69, or on an SQLite without
/// FTS5 trigrams, have none.
pub async fn index_exists(conn: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE name = 'orchestration_v2_message_search'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

// What the index stores: a message's readable text with apostrophes folded. Migrations 69 and 74
// create the triggers before migration 81 adds search_text, and a rebuild can run on a database
// that has not migrated, so those fall back to the stored text.
async fn indexed_text(conn: &mut SqliteConnection) -> Result<fn(&str) -> String, sqlx::Error> {
    let column: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM pragma_table_info('orchestration_v2_projection_messages')
         WHERE name = 'search_text'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(if column.is_some() {
        folded_message_search_text
    } else {
        |row: &str| indexed_message_text(&format!("{row}.payload_json"))
    })
}

async fn drop_triggers(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    for name in [
        "insert",
        "update",
        "delete",
        "thread_exclude",
        "thread_include",
    ] {
        exec(
            conn,
            &format!("DROP TRIGGER IF EXISTS orchestration_v2_message_search_{name}"),
        )
        .await?;
    }
    Ok(())
}

pub async fn create_triggers(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    drop_triggers(conn).await?;
    let text = indexed_text(conn).await?;
    exec(
        conn,
        &format!(
            "CREATE TRIGGER orchestration_v2_message_search_insert
             AFTER INSERT ON orchestration_v2_projection_messages
             WHEN {condition}
             BEGIN
               INSERT INTO orchestration_v2_message_search (rowid, text)
               SELECT new.rowid, {text}
               WHERE json_extract(new.payload_json, '$.text') IS NOT NULL;
             END",
            condition = indexed_message_condition("new"),
            text = text("new"),
        ),
    )
    .await?;
    // Streaming deltas rewrite the row many times a second; skip them until the message settles.
    // Upserts rewrite every column, so re-index only when what the index stores changed.
    // Deleting a rowid the index never held is a no-op.
    exec(
        conn,
        &format!(
            "CREATE TRIGGER orchestration_v2_message_search_update
             AFTER UPDATE ON orchestration_v2_projection_messages
             WHEN (old.streaming = 0 OR new.streaming = 0)
               AND (
                 old.streaming IS NOT new.streaming
                 OR old.role IS NOT new.role
                 OR NOT (json_valid(old.payload_json) AND json_valid(new.payload_json))
                 OR {old_text} IS NOT {new_text}
                 OR json_extract(old.payload_json, '$.createdBy')
                   IS NOT json_extract(new.payload_json, '$.createdBy')
               )
             BEGIN
               DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid AND old.streaming = 0;
               INSERT INTO orchestration_v2_message_search (rowid, text)
               SELECT new.rowid, {new_text}
               WHERE {condition}
                 AND json_extract(new.payload_json, '$.text') IS NOT NULL;
             END",
            old_text = text("old"),
            new_text = text("new"),
            condition = indexed_message_condition("new"),
        ),
    )
    .await?;
    exec(
        conn,
        "CREATE TRIGGER orchestration_v2_message_search_delete
         AFTER DELETE ON orchestration_v2_projection_messages
         WHEN old.streaming = 0
         BEGIN
           DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid;
         END",
    )
    .await?;
    let delete_thread_messages = "
               DELETE FROM orchestration_v2_message_search
               WHERE rowid IN (
                 SELECT messages.rowid
                 FROM orchestration_v2_projection_messages AS messages
                 WHERE messages.thread_id = new.thread_id
                   AND messages.streaming = 0
               );";
    // Keep archived, deleted, and departed threads out of FTS5 so they never eat the candidate cap.
    exec(
        conn,
        &format!(
            "CREATE TRIGGER orchestration_v2_message_search_thread_exclude
             AFTER UPDATE ON orchestration_v2_projection_threads
             WHEN NOT ({old}) AND ({new})
             BEGIN{delete_thread_messages}
             END",
            old = excluded_thread_sql("old"),
            new = excluded_thread_sql("new"),
        ),
    )
    .await?;
    exec(
        conn,
        &format!(
            "CREATE TRIGGER orchestration_v2_message_search_thread_include
             AFTER UPDATE ON orchestration_v2_projection_threads
             WHEN ({old}) AND NOT ({new})
             BEGIN{delete_thread_messages}
               INSERT INTO orchestration_v2_message_search (rowid, text)
               SELECT messages.rowid, {text}
               FROM orchestration_v2_projection_messages AS messages
               WHERE messages.thread_id = new.thread_id
                 AND {condition}
                 AND json_extract(messages.payload_json, '$.text') IS NOT NULL;
             END",
            old = excluded_thread_sql("old"),
            new = excluded_thread_sql("new"),
            text = text("messages"),
            condition = indexed_message_condition("messages"),
        ),
    )
    .await
}

/// Replaces the search triggers with their current definition, where the index exists.
pub async fn recreate_triggers(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    if !index_exists(conn).await? {
        return Ok(());
    }
    create_triggers(conn).await
}

/// Clears and refills the index. The caller supplies the transaction: an interrupt between clear
/// and refill would leave an empty index that nothing repairs.
pub(crate) async fn rebuild_in_transaction(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    if !index_exists(conn).await? {
        return Ok(());
    }
    let text = indexed_text(conn).await?;
    exec(
        conn,
        "INSERT INTO orchestration_v2_message_search (orchestration_v2_message_search)
         VALUES ('delete-all')",
    )
    .await?;
    exec(
        conn,
        &format!(
            "INSERT INTO orchestration_v2_message_search (rowid, text)
             SELECT messages.rowid, {text}
             FROM orchestration_v2_projection_messages AS messages
             WHERE {condition}
               AND json_extract(messages.payload_json, '$.text') IS NOT NULL",
            text = text("messages"),
            condition = indexed_message_condition("messages"),
        ),
    )
    .await
}

/// Refills the search index from the messages table. The index is keyed by message rowid, so
/// anything that may renumber or copy rows (VACUUM, a database copy) rebuilds it.
pub async fn rebuild(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    rebuild_in_transaction(&mut tx).await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_search_text_is_none_when_nothing_reads_differently() {
        assert_eq!(
            readable_search_text("plain [link](https://example.com) text"),
            None
        );
    }

    #[test]
    fn readable_search_text_unescapes_file_mention_labels() {
        assert_eq!(
            readable_search_text(r"open [\_\_init\_\_.py](src/__init__.py) now").as_deref(),
            Some("open __init__.py now")
        );
        assert_eq!(
            readable_search_text("see [a&#91;0&#93;](<my file.rs>)").as_deref(),
            Some("see a[0]")
        );
    }

    #[test]
    fn readable_search_text_reads_quotes_as_their_words() {
        let text = "[Assistant quote](t3-citation://v1/e/t/m?text=the+words&start=0&end=9&prefix=&suffix=)";
        assert_eq!(readable_search_text(text).as_deref(), Some("the words"));
    }
}
