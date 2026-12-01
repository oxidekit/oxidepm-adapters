//! Structural checks for the JSON Schemas used by the web integration tests.

use serde_json::Value;

pub fn check(schema: &Value, value: &Value) -> Result<(), String> {
    check_at(schema, value, "$")
}

fn has_type(value: &Value, kind: &str) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => panic!("unsupported schema type {kind}"),
    }
}

fn check_at(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    match &schema["type"] {
        Value::String(kind) if !has_type(value, kind) => {
            return Err(format!("{path}: expected {kind}"));
        }
        Value::Array(kinds)
            if !kinds
                .iter()
                .any(|kind| has_type(value, kind.as_str().unwrap())) =>
        {
            return Err(format!("{path}: expected one of {kinds:?}"));
        }
        _ => {}
    }
    if schema["enum"]
        .as_array()
        .is_some_and(|choices| !choices.contains(value))
    {
        return Err(format!("{path}: value is outside the enum"));
    }
    if schema
        .get("const")
        .is_some_and(|expected| value != expected)
    {
        return Err(format!("{path}: value differs from the constant"));
    }
    if let Some(parts) = schema["allOf"].as_array() {
        for part in parts {
            check_at(part, value, path)?;
        }
    }
    if schema["anyOf"].as_array().is_some_and(|parts| {
        parts
            .iter()
            .all(|part| check_at(part, value, path).is_err())
    }) {
        return Err(format!("{path}: no schema matches the value"));
    }
    if schema
        .get("not")
        .is_some_and(|part| check_at(part, value, path).is_ok())
    {
        return Err(format!("{path}: value matches an excluded schema"));
    }
    if let Some(fields) = value.as_object() {
        if let Some(required) = schema["required"].as_array() {
            for field in required {
                let key = field.as_str().unwrap();
                if !fields.contains_key(key) {
                    return Err(format!("{path}: missing {key}"));
                }
            }
        }
        for (key, value) in fields {
            if let Some(field_schema) = schema["properties"].get(key) {
                check_at(field_schema, value, &format!("{path}.{key}"))?;
            } else if schema["additionalProperties"] == false {
                return Err(format!("{path}: unexpected field {key}"));
            }
        }
    }
    if let Some(items) = value.as_array() {
        if schema["maxItems"]
            .as_u64()
            .is_some_and(|max| items.len() as u64 > max)
        {
            return Err(format!("{path}: too many items"));
        }
        if let Some(item_schema) = schema.get("items") {
            for (i, item) in items.iter().enumerate() {
                check_at(item_schema, item, &format!("{path}[{i}]"))?;
            }
        }
    }
    if let Some(number) = value.as_f64() {
        bounds(schema, number, "minimum", "maximum", path)?;
    }
    if let Some(text) = value.as_str() {
        bounds(
            schema,
            text.chars().count() as f64,
            "minLength",
            "maxLength",
            path,
        )?;
    }
    if let Some(condition) = schema.get("if") {
        let branch = if check_at(condition, value, path).is_ok() {
            "then"
        } else {
            "else"
        };
        if let Some(branch_schema) = schema.get(branch) {
            check_at(branch_schema, value, path)?;
        }
    }
    Ok(())
}

fn bounds(schema: &Value, number: f64, min: &str, max: &str, path: &str) -> Result<(), String> {
    if schema[min].as_f64().is_some_and(|min| number < min) {
        return Err(format!("{path}: below {min}"));
    }
    if schema[max].as_f64().is_some_and(|max| number > max) {
        return Err(format!("{path}: above {max}"));
    }
    Ok(())
}
