//! How the shared request helpers classify a non-200, for both response
//! shapes.
//!
//! `send_request_get_lua_compatible_response_bytes` and its JSON twin are
//! generic: they are given a URL and a flag, and cannot tell this node's own
//! webdriver sidecar from a site the contract named. Fatal is the safe default
//! for that ambiguity, and it is what both keep raising for a bad status.
//!
//! Callers that know which endpoint they are talking to adjust it, in one
//! direction only. `Request` in `install/config/genvm-web-default.lua` lowers
//! it, because its URL is contract-controlled and a failure there is a real
//! observation. `Render` keeps it fatal for the sidecar hop and only adds a
//! `WEBDRIVER_UNAVAILABLE` label, because a broken sidecar means the validator
//! observed nothing and must abstain rather than vote; see `web::tests` in the
//! library. The LLM providers (`src/llm/providers.rs`) all pass
//! `error_on_status = true` and rely on the fatal classification pinned here,
//! so a change to the default would move them too.

//! genvm-tool-test-tags: feature-web-request-status, needs-web

use genvm_common::*;

use genvm_modules::common;
use genvm_modules::scripting::{self, Metrics};
use tokio::io::AsyncWriteExt as _;

/// A one-shot server answering `head` (status line plus headers,
/// `Content-Length` is appended) followed by `body`
async fn serve(head: &'static str, body: &'static [u8]) -> std::net::SocketAddr {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut client, _)) = server.accept().await {
            common::tests::read_request_head(&mut client).await;
            let response = format!("{head}Content-Length: {}\r\n\r\n", body.len());
            client.write_all(response.as_bytes()).await.unwrap();
            client.write_all(body).await.unwrap();
            client.shutdown().await.unwrap();
        }
    });

    addr
}

async fn serve_server_error() -> std::net::SocketAddr {
    serve(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\n",
        br#"{"error":"Internal server error"}"#,
    )
    .await
}

fn metrics() -> sync::DArc<Metrics> {
    sync::DArc::new(Metrics::default())
}

fn get(url: &str) -> reqwest::RequestBuilder {
    common::tests::create_client().unwrap().get(url)
}

/// The module error a call failed with. Panics if it succeeded, or if the
/// failure was not a `ModuleError`
fn module_err(err: anyhow::Error) -> common::ModuleError {
    scripting::try_unwrap_any_err(err).expect("expected a module error")
}

fn assert_status_not_ok(err: common::ModuleError) {
    assert!(
        err.causes.contains(&"STATUS_NOT_OK".to_owned()),
        "unexpected causes: {:?}",
        err.causes
    );
    assert!(
        err.fatal,
        "the generic helper keeps a bad status fatal; lowering it is the \
         caller's decision, see the module docs: {err:?}"
    );
    assert!(
        matches!(
            err.ctx.get("status"),
            Some(genvm_modules_interfaces::GenericValue::Number(s)) if *s == num_bigint::BigInt::from(500)
        ),
        "the status must survive into ctx for the caller to act on: {:?}",
        err.ctx
    );
}

// -- error_on_status = true: raise, fatally ---------------------------

#[tokio::test]
async fn bytes_bad_status_raises_a_fatal_status_not_ok() {
    common::tests::setup();

    let addr = serve_server_error().await;
    let url = format!("http://{addr}/");

    let err = scripting::send_request_get_lua_compatible_response_bytes(
        &metrics(),
        &url,
        get(&url),
        true,
        usize::MAX,
    )
    .await
    .err()
    .expect("a 500 with error_on_status must fail");

    assert_status_not_ok(module_err(err));
}

/// The twin of the above. It is reached whenever the request sets `json`, which
/// every LLM provider does
#[tokio::test]
async fn json_bad_status_raises_a_fatal_status_not_ok() {
    common::tests::setup();

    let addr = serve_server_error().await;
    let url = format!("http://{addr}/");

    let err = scripting::send_request_get_lua_compatible_response_json(
        &metrics(),
        &url,
        get(&url),
        true,
        usize::MAX,
    )
    .await
    .err()
    .expect("a 500 with error_on_status must fail");

    assert_status_not_ok(module_err(err));
}

// -- the JSON body carried in the error ---------------------------------

async fn json_status_error(body: &'static [u8]) -> common::ModuleError {
    let addr = serve(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\n",
        body,
    )
    .await;
    let url = format!("http://{addr}/");

    let err = scripting::send_request_get_lua_compatible_response_json(
        &metrics(),
        &url,
        get(&url),
        true,
        usize::MAX,
    )
    .await
    .err()
    .expect("a 500 with error_on_status must fail");
    module_err(err)
}

/// Integer-valued details, including `u64::MAX`, reach the error as the
/// body, and the error is encodable as calldata
#[tokio::test]
async fn json_error_body_with_integers_is_kept() {
    common::tests::setup();

    let err = json_status_error(br#"{"code":42,"big":18446744073709551615,"two":2}"#).await;
    assert_status_not_ok(err.clone());
    assert!(!err.ctx.contains_key("body_error"), "{:?}", err.ctx);
    let Some(genvm_modules_interfaces::GenericValue::Map(body)) = err.ctx.get("body") else {
        panic!("expected a map body: {:?}", err.ctx);
    };
    let int = |k: &str| match body.get(k) {
        Some(genvm_modules_interfaces::GenericValue::Number(n)) => n.clone(),
        other => panic!("{k}: {other:?}"),
    };
    assert_eq!(int("code"), num_bigint::BigInt::from(42));
    assert_eq!(int("big"), num_bigint::BigInt::from(u64::MAX));
    assert_eq!(int("two"), num_bigint::BigInt::from(2));
    let _ = genlayer_calldata::to_value(&genvm_modules_interfaces::GenericValue::Map(
        err.ctx.clone(),
    ));
}

/// A body with a fraction cannot be carried: the error keeps its
/// classification, url, status and headers, replaces `body` with `body_error`
/// and does not turn the number into text
#[tokio::test]
async fn json_error_body_with_a_fraction_becomes_body_error() {
    common::tests::setup();

    let err = json_status_error(br#"{"retry_after":1.5}"#).await;
    assert_status_not_ok(err.clone());
    assert!(!err.ctx.contains_key("body"), "{:?}", err.ctx);
    assert!(
        matches!(
            err.ctx.get("body_error"),
            Some(genvm_modules_interfaces::GenericValue::Str(m)) if !m.is_empty()
        ),
        "{:?}",
        err.ctx
    );
    assert!(err.ctx.contains_key("url") && err.ctx.contains_key("headers"));
    let _ = genlayer_calldata::to_value(&genvm_modules_interfaces::GenericValue::Map(
        err.ctx.clone(),
    ));
}

// -- error_on_status = false: the status is just data -----------------

#[tokio::test]
async fn bytes_bad_status_is_returned_when_not_erroring_on_status() {
    common::tests::setup();

    let addr = serve_server_error().await;
    let url = format!("http://{addr}/");

    let res = scripting::send_request_get_lua_compatible_response_bytes(
        &metrics(),
        &url,
        get(&url),
        false,
        usize::MAX,
    )
    .await
    .expect("without error_on_status a 500 is an ordinary response");

    assert_eq!(res.status, 500);
    assert_eq!(res.body, br#"{"error":"Internal server error"}"#.to_vec());
}

#[tokio::test]
async fn json_bad_status_is_returned_when_not_erroring_on_status() {
    common::tests::setup();

    let addr = serve_server_error().await;
    let url = format!("http://{addr}/");

    let res = scripting::send_request_get_lua_compatible_response_json(
        &metrics(),
        &url,
        get(&url),
        false,
        usize::MAX,
    )
    .await
    .expect("without error_on_status a 500 is an ordinary response");

    assert_eq!(res.status, 500);
    assert_eq!(
        res.body,
        serde_json::json!({ "error": "Internal server error" })
    );
}

// -- the JSON twin's own failure mode ---------------------------------

/// Only the JSON path can fail this way: a `200` whose body is not JSON. It is
/// fatal for the same reason, and pinned here because the twin had no coverage
/// at all
#[tokio::test]
async fn json_undecodable_body_is_a_fatal_deserializing_error() {
    common::tests::setup();

    let addr = serve(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n",
        b"not json at all",
    )
    .await;
    let url = format!("http://{addr}/");

    let err = scripting::send_request_get_lua_compatible_response_json(
        &metrics(),
        &url,
        get(&url),
        true,
        usize::MAX,
    )
    .await
    .err()
    .expect("an undecodable body must fail");

    let err = module_err(err);
    assert!(
        err.causes.contains(&"DESERIALIZING".to_owned()),
        "unexpected causes: {:?}",
        err.causes
    );
    assert!(err.fatal, "expected a fatal error: {err:?}");
    // the undecodable bytes are kept, so the failure is diagnosable
    assert!(
        matches!(
            err.ctx.get("body"),
            Some(genvm_modules_interfaces::GenericValue::Bytes(b)) if b == b"not json at all"
        ),
        "expected the raw body in ctx: {:?}",
        err.ctx
    );
}
