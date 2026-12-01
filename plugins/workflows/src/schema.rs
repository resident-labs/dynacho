use serde_json::{Map, Value};

pub(crate) fn validate_json_schema(schema: &Value, instance: &Value) -> Result<(), String> {
    validate_at(schema, instance, "$")
}

fn validate_at(schema: &Value, instance: &Value, path: &str) -> Result<(), String> {
    if let Some(allowed) = schema.as_bool() {
        return if allowed {
            Ok(())
        } else {
            Err(format!("{path}: schema rejects all values"))
        };
    }
    let Some(obj) = schema.as_object() else {
        return Err(format!("{path}: invalid schema definition"));
    };
    check_const_and_enum(obj, instance, path)?;
    check_type(obj, instance, path)?;
    check_combinators(obj, instance, path)?;
    match instance {
        Value::String(s) => check_string(obj, s, path),
        Value::Number(n) => check_number(obj, n, path),
        Value::Array(items) => check_array(obj, items, path),
        Value::Object(map) => check_object(obj, map, path),
        Value::Null | Value::Bool(_) => Ok(()),
    }
}

fn check_const_and_enum(
    obj: &Map<String, Value>,
    instance: &Value,
    path: &str,
) -> Result<(), String> {
    if let Some(expected) = obj.get("const")
        && expected != instance
    {
        return Err(format!("{path}: value does not match const"));
    }
    if let Some(Value::Array(variants)) = obj.get("enum")
        && !variants.iter().any(|v| v == instance)
    {
        return Err(format!("{path}: value is not in enum"));
    }
    Ok(())
}

fn check_type(obj: &Map<String, Value>, instance: &Value, path: &str) -> Result<(), String> {
    let Some(ty) = obj.get("type") else {
        return Ok(());
    };
    let nullable = obj
        .get("nullable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if nullable && instance.is_null() {
        return Ok(());
    }
    match ty {
        Value::String(name) => {
            if matches_type(name, instance) {
                Ok(())
            } else {
                Err(format!("{path}: expected type '{name}'"))
            }
        }
        Value::Array(names) => {
            let ok = names
                .iter()
                .filter_map(Value::as_str)
                .any(|name| matches_type(name, instance));
            if ok {
                Ok(())
            } else {
                Err(format!("{path}: value does not match any allowed type"))
            }
        }
        _ => Ok(()),
    }
}

fn matches_type(expected: &str, instance: &Value) -> bool {
    match expected {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "string" => instance.is_string(),
        "array" => instance.is_array(),
        "object" => instance.is_object(),
        "number" => instance.is_number(),
        "integer" => instance
            .as_i64()
            .is_some()
            || instance.as_u64().is_some()
            || instance
                .as_f64()
                .is_some_and(|f| f.is_finite() && f.fract() == 0.0),
        _ => true,
    }
}

fn check_combinators(
    obj: &Map<String, Value>,
    instance: &Value,
    path: &str,
) -> Result<(), String> {
    if let Some(Value::Array(all)) = obj.get("allOf") {
        for sub in all {
            validate_at(sub, instance, path)?;
        }
    }
    if let Some(Value::Array(any)) = obj.get("anyOf")
        && !any.iter().any(|sub| validate_at(sub, instance, path).is_ok())
    {
        return Err(format!("{path}: value matched none of anyOf schemas"));
    }
    if let Some(Value::Array(one)) = obj.get("oneOf") {
        let count = one
            .iter()
            .filter(|sub| validate_at(sub, instance, path).is_ok())
            .count();
        if count != 1 {
            return Err(format!("{path}: value matched {count} of oneOf schemas"));
        }
    }
    if let Some(not_schema) = obj.get("not")
        && validate_at(not_schema, instance, path).is_ok()
    {
        return Err(format!("{path}: value matched forbidden 'not' schema"));
    }
    Ok(())
}

fn check_string(obj: &Map<String, Value>, value: &str, path: &str) -> Result<(), String> {
    let len = value.chars().count();
    if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
        && (len as u64) < min
    {
        return Err(format!("{path}: string shorter than minLength {min}"));
    }
    if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
        && (len as u64) > max
    {
        return Err(format!("{path}: string longer than maxLength {max}"));
    }
    Ok(())
}

fn check_number(
    obj: &Map<String, Value>,
    value: &serde_json::Number,
    path: &str,
) -> Result<(), String> {
    let Some(num) = value.as_f64() else {
        return Ok(());
    };
    if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
        && num < min
    {
        return Err(format!("{path}: {num} < minimum {min}"));
    }
    if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
        && num > max
    {
        return Err(format!("{path}: {num} > maximum {max}"));
    }
    if let Some(min) = obj.get("exclusiveMinimum").and_then(Value::as_f64)
        && num <= min
    {
        return Err(format!("{path}: {num} <= exclusiveMinimum {min}"));
    }
    if let Some(max) = obj.get("exclusiveMaximum").and_then(Value::as_f64)
        && num >= max
    {
        return Err(format!("{path}: {num} >= exclusiveMaximum {max}"));
    }
    Ok(())
}

fn check_array(obj: &Map<String, Value>, items: &[Value], path: &str) -> Result<(), String> {
    if let Some(min) = obj.get("minItems").and_then(Value::as_u64)
        && (items.len() as u64) < min
    {
        return Err(format!("{path}: fewer than minItems {min}"));
    }
    if let Some(max) = obj.get("maxItems").and_then(Value::as_u64)
        && (items.len() as u64) > max
    {
        return Err(format!("{path}: more than maxItems {max}"));
    }
    let Some(item_schema) = obj.get("items") else {
        return Ok(());
    };
    if let Some(tuple) = item_schema.as_array() {
        for (idx, (sub, item)) in tuple.iter().zip(items.iter()).enumerate() {
            validate_at(sub, item, &format!("{path}[{idx}]"))?;
        }
    } else {
        for (idx, item) in items.iter().enumerate() {
            validate_at(item_schema, item, &format!("{path}[{idx}]"))?;
        }
    }
    Ok(())
}

fn check_object(
    obj: &Map<String, Value>,
    map: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    if let Some(Value::Array(req)) = obj.get("required") {
        for field in req.iter().filter_map(Value::as_str) {
            if !map.contains_key(field) {
                return Err(format!("{path}: missing required property '{field}'"));
            }
        }
    }
    let props = obj.get("properties").and_then(Value::as_object);
    if let Some(props_map) = props {
        for (key, sub_schema) in props_map {
            if let Some(val) = map.get(key) {
                validate_at(sub_schema, val, &format!("{path}.{key}"))?;
            }
        }
    }
    check_additional_properties(obj, props, map, path)
}

fn check_additional_properties(
    obj: &Map<String, Value>,
    props: Option<&Map<String, Value>>,
    map: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    let Some(extra_schema) = obj.get("additionalProperties") else {
        return Ok(());
    };
    for (key, val) in map {
        if props.is_some_and(|p| p.contains_key(key)) {
            continue;
        }
        if extra_schema.as_bool() == Some(false) {
            return Err(format!("{path}: additional property '{key}' is not allowed"));
        }
        if extra_schema.is_object() {
            validate_at(extra_schema, val, &format!("{path}.{key}"))?;
        }
    }
    Ok(())
}
