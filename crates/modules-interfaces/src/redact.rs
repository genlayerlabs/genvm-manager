//! Redaction of secret-named fields from generic values
//!
//! Module scripts may put credentials into error contexts or log payloads. A map entry is
//! redacted by *name*: the key is split into components and the entry is replaced when one of
//! them is `key`, `secret`, `token` or `authorization`. Defense in depth against host scripts
//! echoing credentials; it is a pure function of the payload, so it is deterministic

use std::collections::BTreeMap;

use crate::GenericValue;

/// Replaces the value of every redacted entry
pub const REDACTED: &str = "<redacted>";

const SECRET_COMPONENTS: &[&str] = &["key", "secret", "token", "authorization"];

/// Words that, next to `token` and nothing else, make the key a quantity (`token_count`,
/// `max_token`), not a credential. Anything longer (`access_token_used`) stays secret
const QUANTITY_COMPONENTS: &[&str] = &[
    "max", "min", "num", "count", "total", "limit", "used", "usage",
];

/// Splits a key on `_`, `-`, `.`, whitespace and camelCase boundaries, lowercasing each part
///
/// `APIKey` gives `api`, `key`; `X-Api-Key` gives `x`, `api`, `key`
fn components(key: &str) -> Vec<String> {
    let chars: Vec<char> = key.chars().collect();
    let mut res = Vec::new();
    let mut cur = String::new();

    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                res.push(std::mem::take(&mut cur));
            }
            continue;
        }

        if c.is_uppercase() && !cur.is_empty() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            // `aB` starts a part, and so does the last capital of `ABc`
            if prev.is_lowercase() || prev.is_numeric() || (prev.is_uppercase() && next_lower) {
                res.push(std::mem::take(&mut cur));
            }
        }

        cur.extend(c.to_lowercase());
    }

    if !cur.is_empty() {
        res.push(cur);
    }

    res
}

/// Splits a key on delimiters only, so that `AuthoriZation` stays one word
fn delimited_components(key: &str) -> Vec<String> {
    key.split(|c: char| !c.is_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn parts_are_secret(parts: &[String]) -> bool {
    let is_quantity = match parts {
        [a, b] => {
            (a == "token" && QUANTITY_COMPONENTS.contains(&b.as_str()))
                || (b == "token" && QUANTITY_COMPONENTS.contains(&a.as_str()))
        }
        _ => false,
    };

    !is_quantity
        && parts
            .iter()
            .any(|p| SECRET_COMPONENTS.contains(&p.as_str()))
}

/// Whether the value stored under `key` must not be shown
///
/// The key is checked split on delimiters alone, which is case-insensitive whatever
/// the casing, and split on camelCase as well
pub fn is_secret_key(key: &str) -> bool {
    parts_are_secret(&delimited_components(key)) || parts_are_secret(&components(key))
}

/// Redacts, in place, every entry of `map` (and of maps nested in it) whose key is secret
pub fn redact_secret_fields_in_map(map: &mut BTreeMap<String, GenericValue>) {
    for (key, value) in map.iter_mut() {
        if is_secret_key(key) {
            *value = GenericValue::Str(REDACTED.to_owned());
        } else {
            redact_secret_fields(value);
        }
    }
}

/// Redacts secret-named entries of `value`, recursing into maps and arrays
///
/// A matching entry is replaced as a whole, without looking inside
pub fn redact_secret_fields(value: &mut GenericValue) {
    match value {
        GenericValue::Map(map) => redact_secret_fields_in_map(map),
        GenericValue::Array(items) => items.iter_mut().for_each(redact_secret_fields),
        _ => {}
    }
}

/// [`redact_secret_fields`] for a JSON value
pub fn redact_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if is_secret_key(key) {
                    *value = serde_json::Value::String(REDACTED.to_owned());
                } else {
                    redact_json(value);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_json),
        _ => {}
    }
}

/// A redacted copy of `value`, for diagnostics
pub fn redacted_json(value: &serde_json::Value) -> serde_json::Value {
    let mut res = value.clone();
    redact_json(&mut res);
    res
}

/// A redacted JSON copy of anything serializable, for diagnostics
pub fn redacted_serialize<T: serde::Serialize + ?Sized>(value: &T) -> serde_json::Value {
    match serde_json::to_value(value) {
        Ok(mut json) => {
            redact_json(&mut json);
            json
        }
        Err(_) => serde_json::Value::String("<unserializable>".to_owned()),
    }
}

/// The structure of `value` without its content, for provider output nobody inspected
///
/// Keys survive, with secret-named values replaced whole, and so does the kind of each other leaf; strings are reduced to
/// their size, so nothing a provider chose to say reaches a log
pub fn log_shape(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;

    match value {
        Value::String(s) => Value::String(format!("<{} bytes>", s.len())),
        Value::Array(items) => Value::Array(items.iter().map(log_shape).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if is_secret_key(k) {
                        Value::String(REDACTED.to_owned())
                    } else {
                        log_shape(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A diagnostic copy of an HTTP body: redacted if it is JSON, otherwise unchanged
///
/// Use [`log_safe_body`] for logs, which must not carry what cannot be inspected
pub fn redact_body(body: &[u8]) -> Vec<u8> {
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(mut json) => {
            let before = json.clone();
            redact_json(&mut json);
            if json == before {
                body.to_vec()
            } else {
                serde_json::to_vec(&json).unwrap_or_else(|_| REDACTED.as_bytes().to_vec())
            }
        }
        Err(_) => body.to_vec(),
    }
}

/// A body fit for a log line: JSON is redacted, anything opaque is replaced by its size
pub fn log_safe_body(body: &[u8]) -> serde_json::Value {
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(json) => redacted_json(&json),
        Err(_) => serde_json::Value::String(format!("<{} opaque bytes omitted>", body.len())),
    }
}

#[cfg(test)]
#[path = "redact_test.rs"]
mod tests;
