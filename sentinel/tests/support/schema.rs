//! Structural assertions for the committed output schemas.

use serde_json::Value;

pub fn check(schema: &str, doc: &Value) {
    let schema: Value = serde_json::from_str(schema).unwrap();
    check_at(&schema, doc, "$");
}

fn check_at(schema: &Value, doc: &Value, path: &str) {
    let types = &schema["type"];
    let type_matches = |kind: &Value| match kind.as_str().unwrap() {
        "object" => doc.is_object(),
        "array" => doc.is_array(),
        "string" => doc.is_string(),
        "number" => doc.is_number(),
        "integer" => doc.is_i64() || doc.is_u64(),
        "boolean" => doc.is_boolean(),
        "null" => doc.is_null(),
        other => panic!("{path} has an unsupported schema type {other}"),
    };
    assert!(
        types.as_array().map_or_else(
            || type_matches(types),
            |kinds| kinds.iter().any(type_matches)
        ),
        "{path} has the wrong type: {doc}"
    );
    if let Some(allowed) = schema["enum"].as_array() {
        assert!(
            allowed.contains(doc),
            "{path} has an unexpected value: {doc}"
        );
    }
    if let Some(object) = doc.as_object() {
        let properties = &schema["properties"];
        if let Some(required) = schema["required"].as_array() {
            for name in required {
                let name = name.as_str().unwrap();
                assert!(object.contains_key(name), "{path}.{name} is missing");
            }
        }
        for (key, value) in object {
            let path = format!("{path}.{key}");
            if let Some(property) = properties.get(key) {
                check_at(property, value, &path);
            } else {
                assert_ne!(
                    schema["additionalProperties"], false,
                    "{path} is unexpected"
                );
            }
        }
    }
    if let Some(array) = doc.as_array() {
        if let Some(max) = schema["maxItems"].as_u64() {
            assert!(array.len() as u64 <= max, "{path} has too many entries");
        }
        for (index, entry) in array.iter().enumerate() {
            check_at(&schema["items"], entry, &format!("{path}[{index}]"));
        }
    }
    if let Some(number) = doc.as_f64() {
        if let Some(min) = schema["minimum"].as_f64() {
            assert!(number >= min, "{path} is below {min}");
        }
        if let Some(max) = schema["maximum"].as_f64() {
            assert!(number <= max, "{path} is above {max}");
        }
    }
    if let Some((text, max)) = doc.as_str().zip(schema["maxLength"].as_u64()) {
        assert!(text.chars().count() as u64 <= max, "{path} is too long");
    }
}
