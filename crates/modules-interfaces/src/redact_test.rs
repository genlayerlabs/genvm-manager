use super::*;

fn map(entries: Vec<(&str, GenericValue)>) -> GenericValue {
    GenericValue::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    )
}

fn s(v: &str) -> GenericValue {
    GenericValue::Str(v.to_owned())
}

fn json(v: &GenericValue) -> String {
    serde_json::to_string(v).unwrap()
}

#[test]
fn matches_secret_names() {
    for k in [
        "api_key_env_var",
        "apiKey",
        "X-Api-Key",
        "Authorization",
        "authorization",
        "client_secret",
        "refreshToken",
        "KEY",
        "key",
        "APIKey",
        "access.token",
        "api key",
        "token",
    ] {
        assert!(is_secret_key(k), "{k} must match");
    }
}

#[test]
fn skips_other_names() {
    for k in [
        "keyboard",
        "monkey",
        "tokenizer",
        "status",
        "model",
        "keys",
        "",
        "_",
        "secretary",
    ] {
        assert!(!is_secret_key(k), "{k} must not match");
    }
}

#[test]
fn token_quantities_are_allowlisted() {
    for k in [
        "max_tokens",
        "num_tokens",
        "token_count",
        "maxToken",
        "max_token",
        "tokenLimit",
    ] {
        assert!(!is_secret_key(k), "{k} must not match");
    }
}

#[test]
fn credentials_next_to_quantity_words_stay_secret() {
    for k in [
        "access_token",
        "secret_count",
        "access_token_used",
        "prompt_access_token",
        "max_api_key",
        "token_count_secret",
    ] {
        assert!(is_secret_key(k), "{k} must match");
    }
}

#[test]
fn json_and_body_helpers() {
    let mut v = serde_json::json!({"access_token_used": "SECRET", "a": [{"X-Api-Key": "SECRET"}], "max_tokens": 5});
    redact_json(&mut v);
    let out = v.to_string();
    assert!(
        !out.contains("SECRET") && out.contains("\"max_tokens\":5"),
        "{out}"
    );

    let body = br#"{"access_token":"SECRET","e":"x"}"#;
    let red = String::from_utf8(redact_body(body)).unwrap();
    assert!(!red.contains("SECRET") && red.contains("\"e\""), "{red}");
    assert_eq!(redact_body(b"plain text"), b"plain text");
    assert_eq!(redact_body(br#"{"e":1}"#), br#"{"e":1}"#);

    assert!(!log_safe_body(body).to_string().contains("SECRET"));
    assert!(log_safe_body(b"access_token=SECRET")
        .to_string()
        .contains("omitted"));
    assert!(!log_safe_body(b"access_token=SECRET")
        .to_string()
        .contains("SECRET"));
}

#[test]
fn redacts_nested_maps() {
    let mut v = map(vec![
        ("model", s("m")),
        (
            "host_data",
            map(vec![(
                "custom_plugin_data",
                map(vec![(
                    "plugin_config",
                    map(vec![("api_key_env_var", s("SECRET"))]),
                )]),
            )]),
        ),
    ]);
    redact_secret_fields(&mut v);
    let out = json(&v);
    assert!(!out.contains("SECRET"), "{out}");
    assert!(
        out.contains("<redacted>") && out.contains("\"model\":\"m\""),
        "{out}"
    );
}

#[test]
fn redacts_inside_arrays() {
    let mut v = GenericValue::Array(vec![
        map(vec![("token", s("SECRET")), ("ok", s("fine"))]),
        GenericValue::Array(vec![map(vec![("Authorization", s("SECRET"))])]),
    ]);
    redact_secret_fields(&mut v);
    let out = json(&v);
    assert!(!out.contains("SECRET"), "{out}");
    assert!(out.contains("fine"), "{out}");
}

#[test]
fn matched_key_replaces_whole_value() {
    let mut v = map(vec![(
        "secret",
        map(vec![("anything", s("SECRET")), ("model", s("SECRET2"))]),
    )]);
    redact_secret_fields(&mut v);
    assert_eq!(json(&v), r#"{"secret":"<redacted>"}"#);
}

#[test]
fn redacts_any_value_type() {
    let mut v = map(vec![
        ("key", GenericValue::from(1234_i64)),
        ("token", GenericValue::Bytes(vec![1, 2])),
        ("secret", GenericValue::Null),
    ]);
    redact_secret_fields(&mut v);
    assert_eq!(
        json(&v),
        r#"{"key":"<redacted>","secret":"<redacted>","token":"<redacted>"}"#
    );
}

#[test]
fn mixed_case_delimited_words_match() {
    for k in [
        "AuthoriZation",
        "Proxy-AuthoriZation",
        "X-API-KEY",
        "SeCrEt",
    ] {
        assert!(is_secret_key(k), "{k} must match");
    }
}

#[test]
fn shape_keeps_structure_not_content() {
    let v = serde_json::json!({"a": "SECRET", "b": [{"c": "SECRET", "n": 1}], "t": true});
    let out = log_shape(&v).to_string();
    assert!(!out.contains("SECRET"), "{out}");
    assert!(
        out.contains("\"n\":1") && out.contains("\"t\":true"),
        "{out}"
    );
}

#[test]
fn shape_redacts_secret_named_values_of_any_type() {
    let v = serde_json::json!({
        "access_token": 726418,
        "client_secret": {"value": 814761},
        "key": [83, 69, 67, 82, 69, 84],
        "list": [{"token": true}],
        "n": 5,
    });
    let out = log_shape(&v).to_string();
    for leaked in ["726418", "814761", "83", "true"] {
        assert!(!out.contains(leaked), "{leaked} leaked: {out}");
    }
    assert!(out.contains("\"n\":5"), "{out}");
    assert_eq!(out.matches("<redacted>").count(), 4, "{out}");
}
