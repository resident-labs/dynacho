use serde_json::json;

use crate::schema::validate_json_schema;

#[test]
fn validates_object_properties_required_and_additional_properties() {
    let schema = json!({
        "type": "object",
        "required": ["ok", "count"],
        "properties": {
            "ok": { "type": "boolean" },
            "count": { "type": "integer", "minimum": 1, "maximum": 10 },
            "tag": { "type": "string", "enum": ["a", "b"] }
        },
        "additionalProperties": false
    });
    assert!(validate_json_schema(&schema, &json!({ "ok": true, "count": 3, "tag": "a" })).is_ok());
    assert!(validate_json_schema(&schema, &json!({ "ok": true })).is_err());
    assert!(validate_json_schema(&schema, &json!({ "ok": true, "count": 0 })).is_err());
    assert!(validate_json_schema(&schema, &json!({ "ok": true, "count": 3, "extra": 1 })).is_err());
}

#[test]
fn validates_arrays_and_combinators() {
    let schema = json!({
        "type": "array",
        "minItems": 1,
        "items": {
            "oneOf": [
                { "type": "string", "minLength": 2 },
                { "type": "integer", "minimum": 0 }
            ]
        }
    });
    assert!(validate_json_schema(&schema, &json!(["hi", 4])).is_ok());
    assert!(validate_json_schema(&schema, &json!([])).is_err());
    assert!(validate_json_schema(&schema, &json!(["x"])).is_err());
}
