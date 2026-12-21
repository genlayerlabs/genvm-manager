//! A whole provider call, through the LLM context, against a local
//! OpenAI-compatible server: logs carry no credential from the prompt or the
//! provider's answer, while the request on the wire and the result are intact

use std::sync::{Arc, Mutex};

use genvm_common::*;
use genvm_modules_interfaces::llm::PromptAnswerData;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use genvm_modules::common;
use genvm_modules::llm::{self, config, prompt};
use genvm_modules::scripting;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Answers each connection with the next of `answers` (status line, body) and
/// records the request bodies it received
async fn serve(answers: Vec<(&'static str, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();

    tokio::spawn(async move {
        for (status, body) in answers {
            let Ok((mut client, _)) = server.accept().await else {
                return;
            };
            let head = common::tests::read_request_head(&mut client).await;
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse().unwrap())
                .unwrap_or(0);
            let mut req = vec![0u8; len];
            client.read_exact(&mut req).await.unwrap();
            seen2.lock().unwrap().push(String::from_utf8(req).unwrap());

            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            client.write_all(response.as_bytes()).await.unwrap();
            client.shutdown().await.unwrap();
        }
    });

    (url, seen)
}

fn completion(content: &str) -> String {
    serde_json::json!({
        "choices": [{"message": {"content": content}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    })
    .to_string()
}

fn prompt() -> prompt::Internal {
    serde_json::from_value(serde_json::json!({
        "system_message": null,
        "user_message": "hi",
        "temperature": 0.0,
        "images": [],
        "max_tokens": 10,
        "use_max_completion_tokens": false,
        "seed": null,
        "extra": {"api_key": "SECRET-PROMPT-KEY"},
    }))
    .unwrap()
}

#[tokio::test]
async fn provider_call_logs_carry_no_credentials() {
    let captured = Captured::default();
    BaseConfig {
        blocking_threads: 0,
        log_disable: Default::default(),
        log_level: logger::Level::Trace,
        threads: 0,
    }
    .setup_logging(captured.clone())
    .unwrap();

    let leaked_json = r#"{"access_token":"SECRET-ANSWER"}"#;
    let (host, seen) = serve(vec![
        ("200 OK", completion(leaked_json)),
        (
            "200 OK",
            completion(r#"{"access_token":726418,"client_secret":{"value":814761}}"#),
        ),
        (
            "200 OK",
            completion(&serde_json::to_string(leaked_json).unwrap()),
        ),
        (
            "500 Internal Server Error",
            r#"{"access_token":"SECRET-ANSWER"}"#.to_owned(),
        ),
    ])
    .await;

    let backend: config::BackendConfig = serde_json::from_value(serde_json::json!({
        "host": host,
        "provider": "openai-compatible",
        "models": {"m": {"supports_json": true}},
        "key": "the-key",
    }))
    .unwrap();

    let dflt = scripting::CtxPart {
        client: common::tests::create_client().unwrap(),
        client_unfiltered: common::tests::create_client().unwrap(),
        proxy: None,
        metrics: sync::DArc::new(scripting::Metrics::default()),
        node_address: "test_node".to_owned(),
        sign_headers: Arc::new(Default::default()),
        sign_url: Arc::from("test_url"),
        sign_vars: Default::default(),
        hello: Arc::new(genvm_modules_interfaces::GenVMHello {
            genvm_id: genvm_modules_interfaces::GenVMId(999),
            role: genvm_modules_interfaces::Role::Leader,
            host_data: genvm_modules_interfaces::HostData {
                tx_id: "test_tx".to_owned(),
                node_address: "test_node".to_owned(),
                rest: serde_json::Map::new(),
            },
            gas_data: Default::default(),
            initial_time_units_allocation: 0,
        }),
    };
    let ctx = llm::ctx::CtxPart {
        providers: Arc::new(
            [("p".to_owned(), backend.to_provider())]
                .into_iter()
                .collect(),
        ),
        metrics: sync::DArc::new(llm::Metrics::default()),
    };

    let prompt = prompt();
    let run = |format| ctx.exec_prompt_in_provider(&dflt, &prompt, "m", "p", format);

    // JSON content comes back to the script untouched
    let json = run(prompt::ExtendedOutputFormat::JSON).await.unwrap();
    assert!(
        matches!(&json.result, PromptAnswerData::Text(t) if t.contains("SECRET-ANSWER")),
        "the answer must be preserved"
    );

    // a bool answer without `result` is false
    let bool_res = run(prompt::ExtendedOutputFormat::Bool).await.unwrap();
    assert!(matches!(bool_res.result, PromptAnswerData::Bool(false)));

    // a double-encoded answer cannot be parsed into a map: boolean mode warns and answers false
    let bool_res = run(prompt::ExtendedOutputFormat::Bool).await.unwrap();
    assert!(matches!(bool_res.result, PromptAnswerData::Bool(false)));

    // the error path: a failed provider response
    run(prompt::ExtendedOutputFormat::Text).await.unwrap_err();

    let wire = seen.lock().unwrap().clone();
    assert_eq!(wire.len(), 4);
    assert!(
        wire.iter().all(|r| r.contains("SECRET-PROMPT-KEY")),
        "the request must be sent as is: {wire:?}"
    );

    let logged = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(logged.contains("exec_prompt_in_provider"), "{logged}");
    assert!(logged.contains("prompt execution error"), "{logged}");
    assert!(logged.contains("unparseable json response"), "{logged}");
    assert!(!logged.contains("SECRET-PROMPT-KEY"), "{logged}");
    assert!(!logged.contains("SECRET-ANSWER"), "{logged}");
    assert!(
        !logged.contains("726418") && !logged.contains("814761"),
        "{logged}"
    );
}
