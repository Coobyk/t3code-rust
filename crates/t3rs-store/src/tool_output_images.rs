//! Dropping image bytes that a stored tool output carries but no client is served.
//!
//! Image bytes are stored twice; only the size-limited image blocks that are served stay. A
//! viewed image path previews the file itself, so its item serves none.

use serde_json::{Map, Value};

const IMAGE_MIME_KEYS: [&str; 4] = ["mimeType", "mime_type", "media_type", "type"];
const IMAGE_BODY_KEYS: [&str; 3] = ["data", "blob", "base64"];
const MAX_DEPTH: usize = 32;
const MIN_BODY_LENGTH: usize = 64;
const MAX_TOOL_OUTPUT_IMAGES: usize = 8;
const PROVIDER_SEND_TURN_MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Longest base64 body a served tool-output image may carry.
pub const MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH: usize =
    PROVIDER_SEND_TURN_MAX_IMAGE_BYTES.div_ceil(3) * 4;
const SUPPORTED_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/gif", "image/jpeg", "image/png", "image/webp"];
const WORKSPACE_IMAGE_PREVIEW_EXTENSIONS: [&str; 13] = [
    ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jpeg", ".jpg", ".png", ".svg", ".tif",
    ".tiff", ".webp",
];

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn str_field<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

fn has_image_mime(record: &Map<String, Value>) -> bool {
    IMAGE_MIME_KEYS.iter().any(|key| {
        str_field(record, key).is_some_and(|mime| mime.to_lowercase().starts_with("image/"))
    })
}

fn is_image_body(record: &Map<String, Value>, key: Option<&str>) -> bool {
    let kind = record.get("type");
    if kind.and_then(Value::as_str) == Some("image") || key == Some("image") {
        return true;
    }
    if !has_image_mime(record) {
        return false;
    }
    match kind {
        None => true,
        Some(Value::String(kind)) => kind == "base64" || kind.to_lowercase().starts_with("image/"),
        Some(_) => false,
    }
}

fn is_base64_body(value: &Value) -> Option<&str> {
    let text = value.as_str()?;
    if text.len() < MIN_BODY_LENGTH {
        return None;
    }
    let body = text.trim_end_matches('=');
    let padding = text.len() - body.len();
    let valid = padding <= 2
        && !body.is_empty()
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/_-".contains(&byte));
    valid.then_some(text)
}

fn base64_decoded_length(encoded: &str) -> usize {
    encoded.trim_end_matches('=').len() * 3 / 4
}

/// Raster types only, so agent SVG/HTML is never served inline. Returns the base64 body, if any.
fn read_tool_output_image(block: &Value) -> Option<Option<&str>> {
    let block = block.as_object()?;
    if str_field(block, "type") != Some("image") {
        return None;
    }
    let source = block.get("source").and_then(Value::as_object);
    if let Some(source) = source {
        if str_field(source, "type") != Some("base64") {
            return None;
        }
    }
    let (mime_type, data) = match source {
        None => (block.get("mimeType"), block.get("data")),
        Some(source) => (source.get("media_type"), source.get("data")),
    };
    let mime_type = mime_type?.as_str()?.to_lowercase();
    if !SUPPORTED_IMAGE_MIME_TYPES.contains(&mime_type.as_str()) {
        return None;
    }
    Some(data.and_then(Value::as_str))
}

fn output_blocks(value: &Value) -> Vec<&Value> {
    if let Some(blocks) = value.as_array() {
        return blocks.iter().collect();
    }
    if let Some(content) = value.get("content").and_then(Value::as_array) {
        if value.is_object() {
            return content.iter().collect();
        }
    }
    vec![value]
}

/// The image blocks a client is served, in asset-index order.
pub fn tool_output_image_blocks(value: &Value) -> Vec<&Value> {
    output_blocks(value)
        .into_iter()
        .filter(|block| read_tool_output_image(block).is_some())
        .take(MAX_TOOL_OUTPUT_IMAGES)
        .collect()
}

/// The trimmed path a tool's viewed image previews from, when clients can load it.
pub fn viewed_image_preview_path(path: Option<&Value>) -> Option<String> {
    let trimmed = path.and_then(Value::as_str).unwrap_or("").trim();
    if utf16_len(trimmed) > 4096 || trimmed.contains(['\r', '\n']) {
        return None;
    }
    if has_non_file_url_scheme(trimmed) {
        return None;
    }
    let lower = trimmed.to_lowercase();
    WORKSPACE_IMAGE_PREVIEW_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(extension))
        .then(|| trimmed.to_owned())
}

// `scheme://` with a scheme of two or more characters, other than `file:`.
fn has_non_file_url_scheme(path: &str) -> bool {
    let Some((scheme, _)) = path.split_once("://") else {
        return false;
    };
    let mut bytes = scheme.bytes();
    let starts_alpha = bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic());
    let rest_valid = scheme.len() >= 2
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(&byte));
    starts_alpha && rest_valid && !path.to_ascii_lowercase().starts_with("file:")
}

struct StripContext<'a> {
    /// Served blocks, identified by address inside the original output.
    served: Vec<*const Value>,
    _output: &'a Value,
}

fn is_served(context: &StripContext<'_>, value: &Value) -> bool {
    if !context.served.contains(&std::ptr::from_ref(value)) {
        return false;
    }
    match read_tool_output_image(value) {
        Some(Some(data)) => utf16_len(data) <= MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH,
        _ => true,
    }
}

/// Returns the stripped copy, or `None` when `value` is unchanged.
fn strip(
    value: &Value,
    key: Option<&str>,
    context: &StripContext<'_>,
    depth: usize,
) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    match value {
        Value::Array(entries) => {
            let mut next: Option<Vec<Value>> = None;
            for (index, entry) in entries.iter().enumerate() {
                if let Some(stripped) = strip(entry, None, context, depth + 1) {
                    next.get_or_insert_with(|| entries.clone())[index] = stripped;
                }
            }
            next.map(Value::Array)
        }
        Value::Object(record) => {
            if str_field(record, "type") == Some("image") && is_served(context, value) {
                return None;
            }
            let image_body = is_image_body(record, key);
            let mut next: Option<Map<String, Value>> = None;
            let mut removed_body: Option<&str> = None;
            for (entry_key, entry) in record {
                if image_body && IMAGE_BODY_KEYS.contains(&entry_key.as_str()) {
                    if let Some(body) = is_base64_body(entry) {
                        next.get_or_insert_with(|| record.clone()).remove(entry_key);
                        removed_body = Some(body);
                        continue;
                    }
                }
                if let Some(stripped) = strip(entry, Some(entry_key), context, depth + 1) {
                    next.get_or_insert_with(|| record.clone())
                        .insert(entry_key.clone(), stripped);
                }
            }
            if let (Some(next), Some(body)) = (next.as_mut(), removed_body) {
                next.insert("sizeBytes".into(), Value::from(base64_decoded_length(body)));
            }
            next.map(Value::Object)
        }
        _ => None,
    }
}

/// Strips unserved image bytes from a stored turn item. Returns the rewritten item, or `None`
/// when nothing changed (including for anything that is not a `dynamic_tool` with object output).
pub fn strip_unserved_tool_output_image_bytes(item: &Value) -> Option<Value> {
    let record = item.as_object()?;
    if str_field(record, "type") != Some("dynamic_tool") {
        return None;
    }
    let output = record
        .get("output")
        .filter(|output| output.is_object() || output.is_array())?;
    let served = if viewed_image_preview_path(record.get("viewedImagePath")).is_some() {
        Vec::new()
    } else {
        tool_output_image_blocks(output)
            .into_iter()
            .map(std::ptr::from_ref)
            .collect()
    };
    let context = StripContext {
        served,
        _output: output,
    };
    let stripped = strip(output, None, &context, 0)?;
    let mut next = record.clone();
    next.insert("output".into(), stripped);
    Some(Value::Object(next))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn body(length: usize) -> String {
        "A".repeat(length)
    }

    #[test]
    fn keeps_served_image_blocks() {
        let item = json!({
            "type": "dynamic_tool",
            "output": { "content": [{ "type": "image", "mimeType": "image/png", "data": body(128) }] },
        });
        assert_eq!(strip_unserved_tool_output_image_bytes(&item), None);
    }

    #[test]
    fn strips_nested_unserved_bodies_and_records_their_size() {
        let item = json!({
            "type": "dynamic_tool",
            "output": {
                "structuredContent": { "image": { "mime_type": "image/png", "data": body(128) } },
            },
        });
        let stripped = strip_unserved_tool_output_image_bytes(&item).unwrap();
        assert_eq!(
            stripped["output"]["structuredContent"]["image"],
            json!({ "mime_type": "image/png", "sizeBytes": 96 })
        );
    }

    #[test]
    fn a_viewed_image_path_serves_no_blocks() {
        let item = json!({
            "type": "dynamic_tool",
            "viewedImagePath": " shot.PNG ",
            "output": [{ "type": "image", "mimeType": "image/png", "data": body(64) }],
        });
        let stripped = strip_unserved_tool_output_image_bytes(&item).unwrap();
        assert_eq!(
            stripped["output"][0],
            json!({ "type": "image", "mimeType": "image/png", "sizeBytes": 48 })
        );
    }

    #[test]
    fn ignores_other_items_and_short_or_non_base64_bodies() {
        assert_eq!(
            strip_unserved_tool_output_image_bytes(&json!({ "type": "command" })),
            None
        );
        let item = json!({
            "type": "dynamic_tool",
            "output": { "image": { "data": "not base64 !!", "note": body(10) } },
        });
        assert_eq!(strip_unserved_tool_output_image_bytes(&item), None);
    }

    #[test]
    fn remote_urls_are_not_preview_paths() {
        assert_eq!(
            viewed_image_preview_path(Some(&json!("https://x.test/a.png"))),
            None
        );
        assert_eq!(
            viewed_image_preview_path(Some(&json!("file:///tmp/a.png"))).as_deref(),
            Some("file:///tmp/a.png")
        );
    }
}
