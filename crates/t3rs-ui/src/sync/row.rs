//! Wire rows kept as JSON objects.
//!
//! The shell and thread streams send full-row snapshots and key-wise patches. Keeping a
//! row as the object it arrived as makes a patch "overwrite the keys present", keeps
//! fields this client does not render, and stays decodable when a newer server adds one.

use serde_json::{Map, Value};

pub type Row = Map<String, Value>;

pub fn row(value: Value) -> Option<Row> {
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

pub fn rows(value: Option<&Value>) -> Vec<Row> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_object().cloned())
                .collect()
        })
        .unwrap_or_default()
}

pub fn str_field<'a>(row: &'a Row, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

pub fn id(row: &Row) -> &str {
    str_field(row, "id").unwrap_or("")
}

pub fn u64_field(row: &Row, key: &str) -> Option<u64> {
    row.get(key).and_then(Value::as_u64)
}

pub fn bool_field(row: &Row, key: &str) -> bool {
    row.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Null and absent both read as "no value", as upstream's `== null` checks do.
pub fn is_nullish(row: &Row, key: &str) -> bool {
    row.get(key).is_none_or(Value::is_null)
}

/// Replaces the row with the same id in place, or appends.
pub fn upsert(items: &mut Vec<Row>, item: Row) {
    match items
        .iter()
        .position(|candidate| id(candidate) == id(&item))
    {
        Some(index) => items[index] = item,
        None => items.push(item),
    }
}

pub fn remove(items: &mut Vec<Row>, target: &str) -> bool {
    let before = items.len();
    items.retain(|candidate| id(candidate) != target);
    items.len() != before
}

/// Streamed updates land on the newest rows, so search from the end.
pub fn position_from_end(items: &[Row], target: &str) -> Option<usize> {
    items.iter().rposition(|candidate| id(candidate) == target)
}
