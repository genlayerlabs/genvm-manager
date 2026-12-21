use super::*;

fn parse(webdriver: serde_json::Value) -> anyhow::Result<Config> {
    let mut config = serde_json::json!({
        "extra_tld": [],
        "always_allow_hosts": [],
        "threads": 1,
        "blocking_threads": 1,
        "log_disable": "",
        "lua_script_path": "",
        "vm_count": 1,
        "lua_path": "",
        "signer_url": "",
        "signer_headers": {},
        "data_dir": "",
    });
    config
        .as_object_mut()
        .unwrap()
        .extend(webdriver.as_object().unwrap().clone());
    Ok(serde_json::from_value(config)?)
}

/// `(url, effective token)` of each configured webdriver
fn hosts(webdriver: serde_json::Value) -> Vec<(String, Option<String>)> {
    let config = parse(webdriver).unwrap();
    config
        .webdriver_host
        .iter()
        .map(|h| {
            (
                h.url.clone(),
                h.token(&config.webdriver_token).map(str::to_owned),
            )
        })
        .collect()
}

fn host(url: &str, token: Option<&str>) -> (String, Option<String>) {
    (url.to_owned(), token.map(str::to_owned))
}

#[test]
fn webdriver_host_accepts_one_url_or_a_list() {
    assert_eq!(
        hosts(serde_json::json!({ "webdriver_host": "http://a:4444" })),
        vec![host("http://a:4444", None)]
    );
    assert_eq!(
        hosts(serde_json::json!({ "webdriver_host": ["http://a:4444", "http://b:4444"] })),
        vec![host("http://a:4444", None), host("http://b:4444", None)]
    );
    assert!(parse(serde_json::json!({ "webdriver_host": [] })).is_err());
}

#[test]
fn webdriver_host_accepts_url_and_token_objects() {
    assert_eq!(
        hosts(serde_json::json!({
            "webdriver_host": { "url": "http://a:4444", "token": "a-secret" },
        })),
        vec![host("http://a:4444", Some("a-secret"))]
    );
    assert_eq!(
        hosts(serde_json::json!({
            "webdriver_host": [{ "url": "http://a:4444" }, "http://b:4444"],
        })),
        vec![host("http://a:4444", None), host("http://b:4444", None)]
    );
    for webdriver_host in [
        serde_json::json!({ "url": "http://a:4444", "tokne": "a-secret" }),
        serde_json::json!([{ "url": "http://a:4444", "tokne": "a-secret" }]),
    ] {
        let err = format!(
            "{:#}",
            parse(serde_json::json!({ "webdriver_host": webdriver_host }))
                .err()
                .expect("expected rejection")
        );
        assert!(err.contains("tokne"), "{err}");
    }
}

#[test]
fn webdriver_token_applies_to_hosts_without_their_own() {
    assert_eq!(
        hosts(serde_json::json!({
            "webdriver_token": "default-secret",
            "webdriver_host": [
                "http://a:4444",
                { "url": "http://b:4444" },
                { "url": "http://c:4444", "token": "c-secret" },
                { "url": "http://d:4444", "token": "" },
            ],
        })),
        vec![
            host("http://a:4444", Some("default-secret")),
            host("http://b:4444", Some("default-secret")),
            host("http://c:4444", Some("c-secret")),
            host("http://d:4444", None),
        ]
    );
}

#[test]
fn empty_webdriver_token_is_no_token() {
    assert_eq!(
        hosts(serde_json::json!({ "webdriver_token": "", "webdriver_host": "http://a:4444" })),
        vec![host("http://a:4444", None)]
    );
}

#[test]
fn malformed_webdriver_token_is_rejected_without_echoing_it() {
    for config in [
        serde_json::json!({ "webdriver_token": "bad secret", "webdriver_host": "http://a:4444" }),
        serde_json::json!({ "webdriver_token": "bad\nsecret", "webdriver_host": "http://a:4444" }),
        serde_json::json!({ "webdriver_host": { "url": "http://a:4444", "token": "bad secret" } }),
    ] {
        let err = format!("{:#}", parse(config).err().expect("expected rejection"));
        assert!(!err.contains("secret"), "{err}");
    }
}

#[test]
fn token_debug_is_redacted() {
    let token = Token::new("a-secret").unwrap();
    assert!(!format!("{token:?}").contains("a-secret"));
}

fn proxy(url: serde_json::Value) -> anyhow::Result<Config> {
    parse(serde_json::json!({ "webdriver_host": "http://a:4444", "proxy_url": url }))
}

#[test]
fn proxy_url_is_optional() {
    let absent = parse(serde_json::json!({ "webdriver_host": "http://a:4444" })).unwrap();
    assert!(absent.proxy_url.is_none());
    assert!(proxy(serde_json::json!("")).unwrap().proxy_url.is_none());
    assert!(proxy(serde_json::Value::Null).unwrap().proxy_url.is_none());
}

#[test]
fn proxy_url_accepts_only_remote_dns_socks5_with_a_port() {
    for url in [
        "socks5h://proxy_1.internal:1080",
        "socks5h://127.0.0.1:1080/",
        "socks5h://[::1]:1080",
    ] {
        assert!(proxy(serde_json::json!(url)).unwrap().proxy_url.is_some());
    }
    for url in [
        "socks5://proxy:1080",
        "http://proxy:1080",
        "proxy:1080",
        "socks5h://proxy",
        "socks5h://proxy:0",
        "socks5h://:1080",
        "socks5h://proxy:1080/path",
        "socks5h://user:password@proxy:1080",
        // `reqwest` would ignore these and connect directly
        "socks5h://{proxy}:1080",
        "socks5h://pr\u{f6}xy:1080",
        "socks5h://a%20b:1080",
        "socks5h://[proxy]:1080",
    ] {
        assert!(proxy(serde_json::json!(url)).is_err(), "{url}");
    }
}

#[test]
fn an_overlong_proxy_token_matters_only_with_a_proxy() {
    let with = |proxy: &str, length| {
        parse(serde_json::json!({
            "webdriver_host": "http://a:4444",
            "proxy_url": proxy,
            "proxy_token": "t".repeat(length),
        }))
        .unwrap()
        .client_config()
        .is_ok()
    };
    assert!(with("", 129));
    assert!(with("socks5h://proxy:1080", 128));
    assert!(!with("socks5h://proxy:1080", 129));
}
