//! Images a tool returned in its output.

use serde_json::Value;

use crate::image_mime::is_provider_send_turn_supported_image_mime_type;
use crate::limits::PROVIDER_SEND_TURN_MAX_IMAGE_BYTES;

pub const MAX_TOOL_OUTPUT_IMAGES: usize = 8;

/// Base64 length of the largest image a provider accepts.
pub const MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH: usize =
    (PROVIDER_SEND_TURN_MAX_IMAGE_BYTES as usize).div_ceil(3) * 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputImage {
    pub mime_type: String,
    pub data: Option<String>,
}

/// Raster types only, so agent SVG/HTML cannot be served inline.
pub fn read_tool_output_image(block: &Value) -> Option<ToolOutputImage> {
    let object = block.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let source = object.get("source").and_then(Value::as_object);
    let (mime_type, data) = match source {
        Some(source) => {
            if source.get("type").and_then(Value::as_str) != Some("base64") {
                return None;
            }
            (source.get("media_type"), source.get("data"))
        }
        None => (object.get("mimeType"), object.get("data")),
    };
    let mime_type = mime_type?.as_str()?;
    if !is_provider_send_turn_supported_image_mime_type(mime_type) {
        return None;
    }
    Some(ToolOutputImage {
        mime_type: mime_type.to_lowercase(),
        data: data.and_then(Value::as_str).map(str::to_owned),
    })
}

fn output_blocks(value: &Value) -> Vec<&Value> {
    if let Some(blocks) = value.as_array() {
        return blocks.iter().collect();
    }
    if let Some(blocks) = value.get("content").and_then(Value::as_array) {
        if value.is_object() {
            return blocks.iter().collect();
        }
    }
    vec![value]
}

/// The first [`MAX_TOOL_OUTPUT_IMAGES`] image blocks, in output order.
pub fn tool_output_image_blocks(value: &Value) -> Vec<&Value> {
    output_blocks(value)
        .into_iter()
        .filter(|block| read_tool_output_image(block).is_some())
        .take(MAX_TOOL_OUTPUT_IMAGES)
        .collect()
}

/// Order defines the shared tool-output-image asset index.
pub fn tool_output_images(value: &Value) -> Vec<ToolOutputImage> {
    tool_output_image_blocks(value)
        .into_iter()
        .filter_map(read_tool_output_image)
        .collect()
}

/// The same output with image payloads dropped, for storage and the wire.
pub fn omit_tool_output_image_data(value: &Value) -> Value {
    let omit = |block: &Value| match read_tool_output_image(block) {
        Some(ToolOutputImage {
            mime_type,
            data: Some(_),
        }) => serde_json::json!({ "type": "image", "mimeType": mime_type }),
        _ => block.clone(),
    };
    if let Some(blocks) = value.as_array() {
        return Value::Array(blocks.iter().map(omit).collect());
    }
    if let (Some(object), Some(blocks)) = (
        value.as_object(),
        value.get("content").and_then(Value::as_array),
    ) {
        let mut object = object.clone();
        object.insert(
            "content".to_owned(),
            Value::Array(blocks.iter().map(omit).collect()),
        );
        return Value::Object(object);
    }
    omit(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_both_image_block_shapes() {
        let mcp = json!({ "type": "image", "mimeType": "image/PNG", "data": "AAAA" });
        assert_eq!(
            read_tool_output_image(&mcp),
            Some(ToolOutputImage {
                mime_type: "image/png".into(),
                data: Some("AAAA".into())
            })
        );
        let anthropic = json!({
            "type": "image",
            "source": { "type": "base64", "media_type": "image/jpeg", "data": "BBBB" }
        });
        assert_eq!(
            read_tool_output_image(&anthropic).unwrap().mime_type,
            "image/jpeg"
        );
        let url = json!({ "type": "image", "source": { "type": "url", "url": "https://x" } });
        assert_eq!(read_tool_output_image(&url), None);
        let svg = json!({ "type": "image", "mimeType": "image/svg+xml", "data": "AAAA" });
        assert_eq!(read_tool_output_image(&svg), None);
        assert_eq!(read_tool_output_image(&json!("image")), None);
    }

    #[test]
    fn indexes_images_in_output_order_and_caps_them() {
        let image =
            |n: usize| json!({ "type": "image", "mimeType": "image/png", "data": n.to_string() });
        let mut content = vec![json!({ "type": "text", "text": "hi" })];
        content.extend((0..10).map(image));
        let images = tool_output_images(&json!({ "content": content }));
        assert_eq!(images.len(), MAX_TOOL_OUTPUT_IMAGES);
        assert_eq!(images[0].data.as_deref(), Some("0"));
        assert_eq!(images[7].data.as_deref(), Some("7"));

        assert_eq!(tool_output_images(&image(3)).len(), 1);
        assert_eq!(tool_output_images(&json!([image(1), "x"])).len(), 1);
        assert!(tool_output_images(&json!({ "content": "x" })).is_empty());
    }

    #[test]
    fn omits_image_data() {
        let value = json!({
            "isError": false,
            "content": [
                { "type": "text", "text": "hi" },
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } }
            ]
        });
        assert_eq!(
            omit_tool_output_image_data(&value),
            json!({
                "isError": false,
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "image", "mimeType": "image/png" }
                ]
            })
        );
    }

    #[test]
    fn base64_cap_matches_the_image_byte_limit() {
        assert_eq!(MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH, 13_981_016);
    }
}
