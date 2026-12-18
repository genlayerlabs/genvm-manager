//! A module session over a stream: the hello a host sends and the answer a
//! provider gives must not reach the logs, while the caller still gets the answer

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use genvm_common::*;
use genvm_modules_interfaces::llm::{self as llm_iface};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use genvm_modules::common;
use genvm_modules::llm::*;
use genvm_modules::scripting;

const HOST_MARKER: &str = "HOST_MARKER";
const ANSWER_MARKER: &str = "ANSWER_MARKER";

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

/// An OpenAI-compatible server answering every request with `content`
async fn serve(content: String) -> String {
    let body = serde_json::json!({
        "choices": [{"message": {"content": content}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    })
    .to_string();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());

    tokio::spawn(async move {
        while let Ok((mut client, _)) = server.accept().await {
            let head = common::tests::read_request_head(&mut client).await;
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse().unwrap())
                .unwrap_or(0);
            let mut req = vec![0u8; len];
            client.read_exact(&mut req).await.unwrap();

            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            client.write_all(response.as_bytes()).await.unwrap();
            client.shutdown().await.unwrap();
        }
    });

    url
}

fn config(host: String) -> sync::DArc<config::Config> {
    let model = config::ModelConfig {
        enabled: true,
        supports_json: true,
        supports_image: false,
        use_max_completion_tokens: false,
        meta: serde_json::Value::Null,
        timeout: None,
    };
    let backend = config::BackendConfig {
        enabled: true,
        provider: config::Provider::OpenaiCompatible,
        key: "<empty>".to_owned(),
        script_config: config::ScriptBackendConfig {
            models: BTreeMap::from([("model".to_owned(), model)]),
            meta: serde_json::json!({ "priority": 0 }),
            timeout: None,
        },
        host,
    };

    let mut lua_path = std::path::PathBuf::from("../install/lib/genvm-lua")
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    lua_path.push_str("/?.lua;");
    lua_path.push_str(&common::tests::llm_policy_lua_path());

    sync::DArc::new(config::Config {
        base: BaseConfig {
            log_level: logger::Level::Trace,
            threads: 1,
            blocking_threads: 3,
            log_disable: "".to_owned(),
        },
        mod_base: common::ModuleBaseConfig {
            vm_count: 1,
            lua_script_path: "../install/config/genvm-llm-default.lua".to_string(),
            bind_address: None,
            lua_path,
            signer_url: Arc::from(""),
            signer_headers: Arc::new(BTreeMap::new()),
            data_dir: String::new(),
        },
        prompt_templates: config::PromptTemplates {
            eq_comparative: serde_json::Value::Null,
            eq_non_comparative_leader: serde_json::Value::Null,
            eq_non_comparative_validator: serde_json::Value::Null,
        },
        backends: BTreeMap::from([("fake".to_owned(), backend)]),
        meta: serde_json::Value::Null,
        timeout: None,
    })
}

async fn send(host: &mut tokio::io::DuplexStream, data: &[u8]) {
    host.write_u32(data.len() as u32).await.unwrap();
    host.write_all(data).await.unwrap();
}

#[tokio::test]
async fn hello_and_answer_stay_out_of_logs_but_reach_the_caller() {
    let captured = Captured::default();
    BaseConfig {
        blocking_threads: 0,
        log_disable: Default::default(),
        log_level: logger::Level::Trace,
        threads: 0,
    }
    .setup_logging(captured.clone())
    .unwrap();

    let host = serve(serde_json::json!({ "access_token": ANSWER_MARKER }).to_string()).await;
    let config = config(host);
    let backend = &config.backends["fake"];
    let providers: Arc<BTreeMap<_, _>> =
        Arc::new([("fake".to_owned(), backend.to_provider())].into());

    let moved = config.clone();
    let vm_pool = scripting::pool::new(1, move || {
        let moved = moved.clone();
        async move { create_vm(&moved).await }
    })
    .await
    .unwrap();
    let provider = Arc::new(handler::Provider {
        vm_pool,
        config: config.clone(),
        providers,
    });

    let mut hello = common::tests::get_hello();
    Arc::get_mut(&mut hello).unwrap().host_data.rest.insert(
        "custom_plugin_data".to_owned(),
        serde_json::json!({"plugin_config": {"api_key_env_var": HOST_MARKER}}),
    );

    let (mut host, module) = tokio::io::duplex(1 << 16);
    let task = tokio::spawn(common::handle_stream(provider, module, "test", None));

    send(&mut host, &genlayer_calldata::encode_obj(&*hello)).await;
    let message = llm_iface::Message::Prompt {
        payload: llm_iface::PromptPayload {
            images: Vec::new(),
            response_format: llm_iface::OutputFormat::JSON,
            prompt: "reply with json".to_owned(),
        },
        remaining_time_fee_gen_wei: primitive_types::U256::zero(),
    };
    send(&mut host, &genlayer_calldata::encode_obj(&message)).await;

    let len = tokio::time::timeout(std::time::Duration::from_secs(20), host.read_u32())
        .await
        .unwrap()
        .unwrap();
    let mut response = vec![0; len as usize];
    host.read_exact(&mut response).await.unwrap();
    let answer = match genlayer_calldata::decode_obj::<
        genvm_modules_interfaces::Result<llm_iface::PromptAnswer>,
    >(&response)
    .unwrap()
    {
        genvm_modules_interfaces::Result::Ok(answer) => answer,
        _ => panic!("the prompt must succeed"),
    };
    let text = match answer.data {
        llm_iface::PromptAnswerData::Text(text) => text,
        other => panic!("unexpected answer {other:?}"),
    };
    assert!(
        text.contains(ANSWER_MARKER),
        "the answer must be preserved: {text}"
    );

    drop(host);
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();

    let logged = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(logged.contains("read hello"), "{logged}");
    assert!(logged.contains("exec_prompt returned"), "{logged}");
    assert!(!logged.contains(HOST_MARKER), "{logged}");
    assert!(!logged.contains(ANSWER_MARKER), "{logged}");
}
