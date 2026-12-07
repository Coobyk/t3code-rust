//! What a value must look like to fit a wait, a payload or a result.
//!
//! A schema is a JSON Schema document. The checker reads the keywords workflow schemas use:
//! `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`, `items`,
//! `anyOf`/`oneOf`, `allOf`, and `$ref` into `$defs`. Other keywords are ignored.

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct Schema(pub Value);

impl Schema {
    /// Anything at all.
    pub fn any() -> Self {
        Self(json!({}))
    }
    pub fn null() -> Self {
        Self(json!({ "type": "null" }))
    }
    pub fn string() -> Self {
        Self(json!({ "type": "string" }))
    }
    pub fn number() -> Self {
        Self(json!({ "type": "number" }))
    }
    pub fn boolean() -> Self {
        Self(json!({ "type": "boolean" }))
    }
    pub fn array(items: Schema) -> Self {
        Self(json!({ "type": "array", "items": items.0 }))
    }
    /// An object with these fields. Every field is required unless its name ends in `?`.
    pub fn object(fields: &[(&str, Schema)]) -> Self {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for (name, schema) in fields {
            match name.strip_suffix('?') {
                Some(optional) => properties.insert(optional.to_owned(), schema.0.clone()),
                None => {
                    required.push(Value::String((*name).to_owned()));
                    properties.insert((*name).to_owned(), schema.0.clone())
                }
            };
        }
        Self(json!({ "type": "object", "properties": properties, "required": required }))
    }
    pub fn literals(values: &[&str]) -> Self {
        Self(json!({ "type": "string", "enum": values }))
    }

    pub fn json(&self) -> &Value {
        &self.0
    }

    /// Whether the value fits, or what about it does not.
    pub fn check(&self, value: &Value) -> Result<(), String> {
        check_value(&self.0, &self.0, value, "$")
    }
}

/// Checks a value against a schema document kept as JSON.
pub fn check_json(schema: &Value, value: &Value) -> Result<(), String> {
    check_value(schema, schema, value, "$")
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_type(value: &Value, wanted: &str) -> bool {
    match wanted {
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        other => type_name(value) == other,
    }
}

fn check_value(root: &Value, schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let schema = match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return Err(format!("{path} is not allowed")),
        Value::Object(schema) => schema,
        _ => return Ok(()),
    };
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let target = reference
            .strip_prefix('#')
            .and_then(|pointer| root.pointer(pointer))
            .ok_or_else(|| {
                format!("{path} refers to {reference}, which the schema does not define")
            })?;
        return check_value(root, target, value, path);
    }
    match schema.get("type") {
        Some(Value::String(wanted)) if !is_type(value, wanted) => {
            return Err(format!("{path} must be {wanted}, not {}", type_name(value)));
        }
        Some(Value::Array(wanted))
            if !wanted
                .iter()
                .filter_map(Value::as_str)
                .any(|wanted| is_type(value, wanted)) =>
        {
            return Err(format!("{path} must not be {}", type_name(value)));
        }
        _ => {}
    }
    if let Some(expected) = schema.get("const") {
        if expected != value {
            return Err(format!("{path} must be {expected}"));
        }
    }
    if let Some(Value::Array(allowed)) = schema.get("enum") {
        if !allowed.contains(value) {
            return Err(format!(
                "{path} must be one of {}",
                Value::Array(allowed.clone())
            ));
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(options)) = schema.get(key) {
            if !options
                .iter()
                .any(|option| check_value(root, option, value, path).is_ok())
            {
                return Err(format!("{path} fits none of what it may be"));
            }
        }
    }
    if let Some(Value::Array(all)) = schema.get("allOf") {
        for each in all {
            check_value(root, each, value, path)?;
        }
    }
    if let Value::Object(object) = value {
        let properties = schema.get("properties").and_then(Value::as_object);
        if let Some(Value::Array(required)) = schema.get("required") {
            for name in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(name) {
                    return Err(format!("{path}.{name} is missing"));
                }
            }
        }
        for (name, field) in object {
            let field_path = format!("{path}.{name}");
            match properties.and_then(|properties| properties.get(name)) {
                Some(field_schema) => check_value(root, field_schema, field, &field_path)?,
                None => match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        return Err(format!("{field_path} is not expected"))
                    }
                    Some(extra @ Value::Object(_)) => check_value(root, extra, field, &field_path)?,
                    _ => {}
                },
            }
        }
    }
    if let (Value::Array(items), Some(item_schema)) = (value, schema.get("items")) {
        for (index, item) in items.iter().enumerate() {
            check_value(root, item_schema, item, &format!("{path}[{index}]"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_objects_and_their_fields() {
        let schema = Schema::object(&[
            ("choice", Schema::literals(&["yes", "no"])),
            ("reason?", Schema::string()),
        ]);
        assert!(schema.check(&json!({ "choice": "yes" })).is_ok());
        assert!(schema
            .check(&json!({ "choice": "yes", "reason": "ok", "extra": 1 }))
            .is_ok());
        assert_eq!(schema.check(&json!({})).unwrap_err(), "$.choice is missing");
        assert!(schema
            .check(&json!({ "choice": "maybe" }))
            .unwrap_err()
            .contains("must be one of"));
        assert_eq!(
            schema
                .check(&json!({ "choice": "no", "reason": 3 }))
                .unwrap_err(),
            "$.reason must be string, not number"
        );
        assert_eq!(
            schema.check(&json!("yes")).unwrap_err(),
            "$ must be object, not string"
        );
    }

    #[test]
    fn closed_objects_refuse_extra_fields() {
        let schema = Schema(json!({
            "type": "object",
            "properties": { "a": { "type": "integer" } },
            "additionalProperties": false,
        }));
        assert!(schema.check(&json!({ "a": 1 })).is_ok());
        assert_eq!(
            schema.check(&json!({ "a": 1.5 })).unwrap_err(),
            "$.a must be integer, not number"
        );
        assert_eq!(
            schema.check(&json!({ "a": 1, "b": 2 })).unwrap_err(),
            "$.b is not expected"
        );
    }

    #[test]
    fn follows_unions_arrays_and_references() {
        let schema = Schema(json!({
            "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/names" }],
            "$defs": { "names": { "type": "array", "items": { "type": "string" } } },
        }));
        assert!(schema.check(&Value::Null).is_ok());
        assert!(schema.check(&json!(["a", "b"])).is_ok());
        assert!(schema.check(&json!(["a", 2])).is_err());
        assert!(Schema::any().check(&json!({ "anything": [1, 2] })).is_ok());
        assert!(Schema::null().check(&json!(0)).is_err());
    }
}
