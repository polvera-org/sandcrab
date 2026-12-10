//! Local validation of the JSON Schema keywords supported by the deferred catalog.
use serde_json::Value;

pub(super) fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    let mut remaining = 100_000;
    let verdict = check(schema, schema, value, "$", 0, &mut remaining);
    if remaining == 0 {
        return Err("$: schema evaluation limit exceeded".into());
    }
    verdict
}

fn check(
    root: &Value,
    s: &Value,
    v: &Value,
    path: &str,
    depth: usize,
    remaining: &mut usize,
) -> Result<(), String> {
    let reject = |why: &str| Err(format!("{path}: {why}"));
    if *remaining == 0 {
        return reject("schema evaluation limit exceeded");
    }
    *remaining -= 1;
    if depth > 16 {
        *remaining = 0;
        return reject("schema nesting exceeds 16");
    }
    if s == &Value::Bool(false) {
        return reject("value forbidden");
    }
    // Local JSON pointers (`#` and `#/...`) are followed; a reference that does
    // not resolve here (remote, or a missing target) is left to the MCP server.
    if let Some(target) = s["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|p| root.pointer(p))
    {
        check(root, target, v, path, depth + 1, remaining)?;
    }
    let matches_type = |t: &str| match t {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|n| n.fract() == 0.0),
        _ => false,
    };
    if let Some(t) = s.get("type") {
        let ok = match t {
            Value::String(t) => matches_type(t),
            Value::Array(ts) => ts.iter().filter_map(Value::as_str).any(matches_type),
            _ => false,
        };
        if !ok {
            return reject(&format!("expected {t}"));
        }
    }
    if s.get("const").is_some_and(|c| c != v)
        || s["enum"].as_array().is_some_and(|a| !a.contains(v))
    {
        return reject("value outside allowed choices");
    }
    if let Some(o) = v.as_object() {
        for key in s["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !o.contains_key(key) {
                return Err(format!("{path}.{key}: required"));
            }
        }
        // `patternProperties` needs a regex engine this subset does not carry:
        // keys outside `properties` are then left to the MCP server instead of
        // being judged by `additionalProperties`.
        let fallback = s
            .get("additionalProperties")
            .filter(|_| s.get("patternProperties").is_none());
        for (key, val) in o {
            if let Some(sub) = s["properties"].get(key).or(fallback) {
                check(
                    root,
                    sub,
                    val,
                    &format!("{path}.{key}"),
                    depth + 1,
                    remaining,
                )?;
            }
        }
    }
    let length = v
        .as_str()
        .map(|v| (v.chars().count(), "minLength", "maxLength"))
        .or_else(|| v.as_array().map(|a| (a.len(), "minItems", "maxItems")));
    if let Some((n, min, max)) = length
        && (s[min].as_u64().is_some_and(|m| (n as u64) < m)
            || s[max].as_u64().is_some_and(|m| (n as u64) > m))
    {
        return reject("length outside schema bounds");
    }
    if let (Some(items), Some(sub)) = (v.as_array(), s.get("items")) {
        for (i, item) in items.iter().enumerate() {
            check(
                root,
                sub,
                item,
                &format!("{path}[{i}]"),
                depth + 1,
                remaining,
            )?;
        }
    }
    if let Some(n) = v.as_f64() {
        for key in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
            if s[key].as_f64().is_some_and(|b| match key {
                "minimum" => n < b,
                "maximum" => n > b,
                "exclusiveMinimum" => n <= b,
                _ => n >= b,
            }) {
                return reject(key);
            }
        }
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(options) = s[key].as_array() {
            let matches = options
                .iter()
                .filter(|sub| check(root, sub, v, path, depth + 1, remaining).is_ok())
                .count();
            if match key {
                "allOf" => matches != options.len(),
                "anyOf" => matches == 0,
                _ => matches != 1,
            } {
                return reject(key);
            }
        }
    }
    if s.get("not")
        .is_some_and(|sub| check(root, sub, v, path, depth + 1, remaining).is_ok())
    {
        return reject("matched forbidden schema");
    }
    Ok(())
}
