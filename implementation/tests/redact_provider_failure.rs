//! A failed provider response and the request that caused it must not carry
//! credentials into the serialized error or the logs

use std::sync::Arc;

use genvm_common::*;
use tokio::io::AsyncWriteExt as _;

use genvm_modules::common;
use genvm_modules::scripting::{self, Metrics};

const BODY: &[u8] =
    br#"{"error":"nope","access_token":"SECRET","nested":[{"X-Api-Key":"SECRET"}]}"#;

async fn serve(body: &'static [u8]) -> String {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut client, _)) = server.accept().await {
            common::tests::read_request_head(&mut client).await;
            let head = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nSet-Cookie: a=b\r\nX-Auth-Token: SECRET\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            client.write_all(head.as_bytes()).await.unwrap();
            client.write_all(body).await.unwrap();
            client.shutdown().await.unwrap();
        }
    });

    format!("http://{addr}/")
}

fn get(url: &str) -> reqwest::RequestBuilder {
    common::tests::create_client().unwrap().get(url)
}

/// Everything the process logs, at trace level
#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_logs() -> Captured {
    let captured = Captured::default();
    BaseConfig {
        blocking_threads: 0,
        log_disable: Default::default(),
        log_level: logger::Level::Trace,
        threads: 0,
    }
    .setup_logging(captured.clone())
    .unwrap();
    captured
}

fn serialized(err: anyhow::Error) -> String {
    let wire = common::module_error_to_wire::<()>(err, genvm_modules_interfaces::GenVMId(0));
    serde_json::to_string(&wire).unwrap()
}

/// One test: the logger is process-wide, so the cases must not interleave
#[tokio::test]
async fn failed_response_is_redacted_in_error_and_logs() {
    let captured = capture_logs();
    let metrics = sync::DArc::new(Metrics::default());
    let url = serve(BODY).await;

    for json in [false, true] {
        let err = if json {
            scripting::send_request_get_lua_compatible_response_json(
                &metrics,
                &url,
                get(&url),
                true,
                usize::MAX,
            )
            .await
            .err()
        } else {
            scripting::send_request_get_lua_compatible_response_bytes(
                &metrics,
                &url,
                get(&url),
                true,
                usize::MAX,
            )
            .await
            .err()
        }
        .expect("a 500 must fail");

        let raw = serialized(err);
        assert!(raw.contains("STATUS_NOT_OK"), "json={json}: {raw}");
        assert!(!raw.contains("SECRET"), "json={json}: {raw}");
        // the same bytes spelled as a JSON array of numbers, how an unredacted header would show
        assert!(!raw.contains("83,69,67,82,69,84"), "json={json}: {raw}");
    }

    let logged = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(logged.contains("read body"), "{logged}");
    assert!(!logged.contains("SECRET"), "{logged}");
}

/// Successful responses are handed to the script untouched
#[tokio::test]
async fn successful_response_is_preserved() {
    let metrics = sync::DArc::new(Metrics::default());

    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut client, _) = server.accept().await.unwrap();
        common::tests::read_request_head(&mut client).await;
        let body = br#"{"access_token":"KEEP"}"#;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        client.write_all(head.as_bytes()).await.unwrap();
        client.write_all(body).await.unwrap();
        client.shutdown().await.unwrap();
    });

    let res = scripting::send_request_get_lua_compatible_response_json(
        &metrics,
        &url,
        get(&url),
        true,
        usize::MAX,
    )
    .await
    .unwrap();
    assert_eq!(res.body["access_token"], "KEEP");
}
