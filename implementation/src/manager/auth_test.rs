use super::*;
use crate::manager::{create_router, run, test_support};
use reqwest::{Client, Method};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn serve(token: Option<&str>) -> String {
    let app = test_support::app_ctx("dev".into(), test_support::NO_LINES, |config| {
        run::Ctx::new(config).unwrap()
    })
    .await;
    let router = create_router(app, token.map(Token::new));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

fn client() -> Client {
    Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn every_route_challenges_before_extracting_the_request() {
    let url = serve(Some("secret")).await;
    let client = client();
    for (method, path) in [
        (Method::GET, "/ws"),
        (Method::GET, "/status"),
        (Method::GET, "/genvm/1/artifact"),
        (Method::GET, "/permits"),
        (Method::GET, "/vm-error/describe"),
        (Method::POST, "/permits"),
        (Method::POST, "/contract/detect-version"),
        (Method::POST, "/llm/check"),
        (Method::POST, "/log/level"),
        (Method::POST, "/manifest/reload"),
        (Method::POST, "/module/start"),
        (Method::POST, "/module/restart"),
        (Method::POST, "/module/stop"),
    ] {
        let response = client
            .request(method, format!("{url}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
    }
}

#[tokio::test]
async fn only_one_matching_bearer_is_accepted() {
    let url = format!("{}/status", serve(Some("secret")).await);
    let client = client();
    for value in [
        "Basic secret",
        "Bearer",
        "Bearer SECRET",
        "Bearer secret-more",
    ] {
        let response = client
            .get(&url)
            .header(header::AUTHORIZATION, value)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{value}");
        assert_eq!(
            response.text().await.unwrap(),
            r#"{"error":"Unauthorized"}"#
        );
    }
    let duplicate = client
        .get(&url)
        .bearer_auth("secret")
        .bearer_auth("other")
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::UNAUTHORIZED);
    let valid = client.get(&url).bearer_auth("secret").send().await.unwrap();
    assert_eq!(valid.status(), StatusCode::OK);
}

#[tokio::test]
async fn bearer_on_the_upgrade_opens_the_manager_socket() {
    let url = serve(Some("secret")).await.replace("http://", "ws://");
    let mut request = format!("{url}/ws").into_client_request().unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer secret"),
    );
    let (_, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
}

#[tokio::test]
async fn custom_module_config_requires_an_authenticated_request() {
    let open = serve(None).await;
    let protected = serve(Some("secret")).await;
    let client = client();
    let status = client.get(format!("{open}/status")).send().await.unwrap();
    assert_eq!(status.status(), StatusCode::OK);

    let config: serde_json::Value = genvm_common::yaml::from_str(include_str!(
        "../../../install/config/genvm-module-web.yaml"
    ))
    .unwrap();
    let body = serde_json::json!({"module_type": "Web", "config": config, "user_error": true});
    for path in ["/module/start", "/module/restart"] {
        let start = |url: &str| {
            client
                .post(format!("{url}{path}"))
                .bearer_auth("secret")
                .json(&body)
        };
        let denied = start(&open).send().await.unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");
        let allowed = start(&protected).send().await.unwrap();
        assert_eq!(allowed.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn installed_module_config_remains_available_without_a_token() {
    let request = Request::new(axum::body::Body::from(
        r#"{"module_type":"Web","config":null}"#,
    ));
    let req = modules::StartRequest::from_request(request, &())
        .await
        .unwrap();
    assert_eq!(req.config, serde_json::Value::Null);
}

/// Re-executes itself, as the environment is shared with the tests running in parallel
#[test]
fn reading_the_token_removes_it_from_the_environment() {
    const FIXTURE: &str = "GENVM_TEST_TAKE_AUTH_TOKEN";

    if std::env::var_os(FIXTURE).is_some() {
        let token = Token::take_from_env();
        assert!(std::env::var_os(TOKEN_ENV).is_none());
        match std::env::var(FIXTURE).unwrap().as_str() {
            "valid" => assert!(token.unwrap().is_some()),
            "invalid" => assert!(token.is_err()),
            other => panic!("unknown fixture {other}"),
        }
        return;
    }

    for (fixture, value) in [("valid", "secret"), ("invalid", "not a token")] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "manager::auth::tests::reading_the_token_removes_it_from_the_environment",
            ])
            .env(FIXTURE, fixture)
            .env(TOKEN_ENV, value)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{fixture}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
