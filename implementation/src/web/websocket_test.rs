use super::*;

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use genvm_modules_interfaces::GenericValue;
use tokio_tungstenite::tungstenite::{
    self,
    handshake::server::{ErrorResponse, Request, Response},
    Message,
};

type ServerStream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;
type Answer = genvm_modules_interfaces::Result<web_iface::RenderAnswer>;

const TIMEOUT: Duration = Duration::from_secs(5);
const SIZE_LIMIT: u32 = 1024;

/// Runs `serve` on every accepted WebSocket, choosing the first offered subprotocol
async fn serve<F>(serve: impl Fn(ServerStream) -> F + Send + 'static) -> String
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    serve_with_response(serve, |_| {}).await
}

/// [`serve`] that lets `edit` change the handshake response
#[allow(clippy::result_large_err)]
async fn serve_with_response<F>(
    serve: impl Fn(ServerStream) -> F + Send + 'static,
    edit: impl Fn(&mut Response) + Copy + Send + Sync + Unpin + 'static,
) -> String
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", server.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((client, _)) = server.accept().await {
            let accept = move |request: &Request, mut response: Response| {
                if let Some(offered) = request.headers().get("sec-websocket-protocol") {
                    let first = offered.to_str().unwrap().split(',').next().unwrap();
                    response
                        .headers_mut()
                        .insert("sec-websocket-protocol", first.parse().unwrap());
                }
                edit(&mut response);
                Ok::<_, ErrorResponse>(response)
            };
            if let Ok(stream) = tokio_tungstenite::accept_hdr_async(client, accept).await {
                tokio::spawn(serve(stream));
            }
        }
    });
    url
}

async fn echo(mut stream: ServerStream) {
    while let Some(Ok(message)) = stream.next().await {
        if message.is_text() || message.is_binary() {
            stream.send(message).await.unwrap();
        }
    }
}

/// The executor's side of a connection to the web module
struct Host {
    stream: tokio::io::DuplexStream,
    module: tokio::task::JoinHandle<()>,
    /// Keeps the pooled Lua VMs alive after `module` finishes
    _handler: crate::manager::modules::StreamHandler,
}

impl Host {
    async fn new(allow_loopback: bool) -> Self {
        let mut config = test_config("http://127.0.0.1:1".to_owned());
        if allow_loopback {
            config.always_allow_hosts.push("127.0.0.1".into());
        }
        Self::with_config(config).await
    }

    async fn with_config(mut config: config::Config) -> Self {
        config.max_websocket_receive_timeout = common::Timeout::from_secs(1);
        let (cancel, _canceller) = genvm_common::cancellation::make();
        let (handler, _, _) = create_web_module(cancel, config).await.unwrap();
        let (mut stream, module) = tokio::io::duplex(4096);
        let module = tokio::spawn(handler(Box::new(module), None));
        common::write_message(
            &mut stream,
            &calldata::encode_obj(&*common::tests::get_hello()),
        )
        .await
        .unwrap();
        Self {
            stream,
            module,
            _handler: handler,
        }
    }

    async fn call(&mut self, message: web_iface::Message) -> Answer {
        common::write_message(&mut self.stream, &calldata::encode_obj(&message))
            .await
            .unwrap();
        let answer = tokio::time::timeout(TIMEOUT, common::read_message(&mut self.stream))
            .await
            .expect("module did not answer")
            .unwrap()
            .expect("module closed the connection");
        calldata::decode_obj(&answer).unwrap()
    }

    async fn try_connect(&mut self, url: &str, protocols: &[&str]) -> Answer {
        self.call(web_iface::Message::WebSocketConnect(
            web_iface::WebSocketConnectPayload {
                url: url.to_owned(),
                headers: [("Upgrade".to_owned(), "h2c".into())].into(),
                protocols: protocols.iter().map(|x| x.to_string()).collect(),
            },
        ))
        .await
    }

    async fn connect(&mut self, url: &str) -> u64 {
        match self.try_connect(url, &[]).await {
            Answer::Ok(web_iface::RenderAnswer::WebSocket(ws)) => ws.socket,
            other => panic!("connect failed: {}", describe(other)),
        }
    }

    async fn send(&mut self, socket: u64, message: web_iface::WebSocketMessage) -> Answer {
        self.call(web_iface::Message::WebSocketSend(
            web_iface::WebSocketSendPayload { socket, message },
        ))
        .await
    }

    async fn receive(&mut self, socket: u64, timeout_ms: u64) -> Answer {
        self.receive_limited(socket, timeout_ms, SIZE_LIMIT).await
    }

    async fn receive_limited(&mut self, socket: u64, timeout_ms: u64, size_limit: u32) -> Answer {
        self.call(web_iface::Message::WebSocketReceive(
            web_iface::WebSocketReceivePayload { socket, timeout_ms },
            size_limit,
        ))
        .await
    }

    async fn close(&mut self, socket: u64) -> Answer {
        self.call(web_iface::Message::WebSocketClose(
            web_iface::WebSocketClosePayload { socket },
        ))
        .await
    }
}

fn describe(answer: Answer) -> String {
    match answer {
        Answer::Ok(answer) => format!("Ok({})", serde_json::to_string(&answer).unwrap()),
        Answer::UserError(err) => format!("UserError({err:?})"),
        Answer::FatalError(err) => format!("FatalError({err})"),
    }
}

#[track_caller]
fn assert_done(answer: Answer) {
    assert!(
        matches!(answer, Answer::Ok(web_iface::RenderAnswer::Done)),
        "{}",
        describe(answer)
    );
}

#[track_caller]
fn assert_message(answer: Answer, expected: web_iface::WebSocketMessage) {
    match answer {
        Answer::Ok(web_iface::RenderAnswer::WebSocketMessage(got)) => assert_eq!(got, expected),
        other => panic!("expected a message, got {}", describe(other)),
    }
}

/// Asserts a non-fatal error with this only cause and returns its context
#[track_caller]
fn assert_error(answer: Answer, cause: &str) -> std::collections::BTreeMap<String, GenericValue> {
    let Answer::UserError(GenericValue::Map(mut err)) = answer else {
        panic!("expected {cause}, got {}", describe(answer));
    };
    let Some(GenericValue::Array(causes)) = err.remove("causes") else {
        panic!("no causes in {err:?}");
    };
    assert!(
        matches!(&causes[..], [GenericValue::Str(got)] if got == cause),
        "expected {cause}, got {causes:?}"
    );
    match err.remove("ctx") {
        Some(GenericValue::Map(ctx)) => ctx,
        ctx => panic!("bad ctx {ctx:?}"),
    }
}

fn text(data: &str) -> web_iface::WebSocketMessage {
    web_iface::WebSocketMessage::Text(data.to_owned())
}

#[tokio::test]
async fn text_and_binary_round_trip() {
    let url = serve(echo).await;
    let mut host = Host::new(true).await;
    let socket = host.connect(&url).await;

    let binary = web_iface::WebSocketMessage::Binary(vec![0, 0xff, 1]);
    assert_done(host.send(socket, text("hello")).await);
    assert_done(host.send(socket, binary.clone()).await);
    assert_message(host.receive(socket, 1000).await, text("hello"));
    assert_message(host.receive(socket, 1000).await, binary);

    assert_done(host.close(socket).await);
    assert_done(host.close(socket).await);
    assert_error(host.send(socket, text("late")).await, "WEBSOCKET_CLOSED");
}

#[tokio::test]
async fn sockets_are_independent() {
    let url = serve(echo).await;
    let mut host = Host::new(true).await;
    let first = host.connect(&url).await;
    let second = host.connect(&url).await;
    assert_ne!(first, second);

    assert_done(host.send(first, text("first")).await);
    assert_done(host.send(second, text("second")).await);
    assert_message(host.receive(second, 1000).await, text("second"));
    assert_message(host.receive(first, 1000).await, text("first"));
}

#[tokio::test]
async fn subprotocol_is_negotiated() {
    let url = serve(echo).await;
    let mut host = Host::new(true).await;
    match host.try_connect(&url, &["graphql-ws", "json"]).await {
        Answer::Ok(web_iface::RenderAnswer::WebSocket(ws)) => {
            assert_eq!(ws.protocol.as_deref(), Some("graphql-ws"))
        }
        other => panic!("connect failed: {}", describe(other)),
    }
}

#[tokio::test]
async fn repeated_handshake_headers() {
    let split_connection = serve_with_response(echo, |response| {
        let headers = response.headers_mut();
        headers.insert("connection", "keep-alive".parse().unwrap());
        headers.append("connection", "Upgrade".parse().unwrap());
    });
    let two_protocols = serve_with_response(echo, |response| {
        let headers = response.headers_mut();
        headers.append("sec-websocket-protocol", "json".parse().unwrap());
    });

    let mut host = Host::new(true).await;
    host.connect(&split_connection.await).await;
    assert_error(
        host.try_connect(&two_protocols.await, &["graphql-ws", "json"])
            .await,
        "WEBSOCKET_HANDSHAKE_FAILED",
    );
}

#[tokio::test]
async fn receive_timeout_is_clamped_and_keeps_the_socket() {
    let url = serve(echo).await;
    let mut host = Host::new(true).await;
    let socket = host.connect(&url).await;

    // `call` gives up long before the requested timeout
    assert_error(host.receive(socket, u64::MAX).await, "WEBSOCKET_TIMEOUT");
    assert_done(host.send(socket, text("still open")).await);
    assert_message(host.receive(socket, 1000).await, text("still open"));
}

#[tokio::test]
async fn pings_do_not_extend_the_timeout() {
    let url = serve(|mut stream| async move {
        while stream.send(Message::Ping(Default::default())).await.is_ok() {}
    })
    .await;
    let mut host = Host::new(true).await;
    let socket = host.connect(&url).await;
    assert_error(host.receive(socket, 200).await, "WEBSOCKET_TIMEOUT");
}

#[tokio::test]
async fn peer_close_is_reported_and_acknowledged() {
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel();
    let url = serve(move |mut stream| {
        let reply = reply_tx.clone();
        async move {
            stream
                .close(Some(tungstenite::protocol::CloseFrame {
                    code: 4001.into(),
                    reason: "bye".into(),
                }))
                .await
                .unwrap();
            let acknowledged = matches!(
                tokio::time::timeout(TIMEOUT, stream.next()).await,
                Ok(Some(Ok(Message::Close(_))))
            );
            reply.send(acknowledged).unwrap();
        }
    })
    .await;
    let mut host = Host::new(true).await;
    let socket = host.connect(&url).await;

    let ctx = assert_error(host.receive(socket, 1000).await, "WEBSOCKET_CLOSED");
    assert!(matches!(ctx["code"], GenericValue::Number(code) if code == 4001.0));
    assert!(matches!(&ctx["reason"], GenericValue::Str(reason) if reason == "bye"));
    assert_error(host.receive(socket, 1000).await, "WEBSOCKET_CLOSED");
    assert_eq!(reply_rx.recv().await, Some(true));
}

#[tokio::test]
async fn message_over_the_limit_closes_the_socket() {
    let url = serve(echo).await;
    let mut host = Host::new(true).await;
    let socket = host.connect(&url).await;

    let fits = "x".repeat(SIZE_LIMIT as usize);
    assert_done(host.send(socket, text(&fits)).await);
    assert_message(host.receive(socket, 1000).await, text(&fits));

    assert_done(host.send(socket, text(&(fits + "x"))).await);
    assert_error(
        host.receive(socket, 1000).await,
        "WEBSOCKET_MESSAGE_TOO_LARGE",
    );
    assert_error(host.receive(socket, 1000).await, "WEBSOCKET_CLOSED");
}

#[tokio::test]
async fn oversized_send_keeps_the_socket() {
    let url = serve(echo).await;
    let mut host = Host::new(true).await;
    let socket = host.connect(&url).await;

    let max = super::super::websocket::MAX_MESSAGE_SIZE;
    let over = web_iface::WebSocketMessage::Binary(vec![0; max + 1]);
    assert_error(host.send(socket, over).await, "WEBSOCKET_MESSAGE_TOO_LARGE");
    assert_done(host.send(socket, text("still open")).await);
    assert_message(host.receive(socket, 1000).await, text("still open"));
}

#[tokio::test]
async fn received_message_is_bounded_whatever_the_host_allows() {
    let url = serve(|mut stream| async move {
        let max = super::super::websocket::MAX_MESSAGE_SIZE;
        let _ = stream.send(Message::binary(vec![0; max])).await;
        let _ = stream.send(Message::binary(vec![0; max + 1])).await;
    })
    .await;
    let mut host = Host::new(true).await;
    let socket = host.connect(&url).await;

    let max = super::super::websocket::MAX_MESSAGE_SIZE;
    assert_message(
        host.receive_limited(socket, 1000, u32::MAX).await,
        web_iface::WebSocketMessage::Binary(vec![0; max]),
    );
    assert_error(
        host.receive_limited(socket, 1000, u32::MAX).await,
        "WEBSOCKET_MESSAGE_TOO_LARGE",
    );
}

#[tokio::test]
async fn open_sockets_are_limited() {
    let url = serve(echo).await;
    let mut host = Host::new(true).await;
    let mut sockets = Vec::new();
    for _ in 0..super::super::websocket::MAX_OPEN {
        sockets.push(host.connect(&url).await);
    }
    assert_error(host.try_connect(&url, &[]).await, "WEBSOCKET_TOO_MANY_OPEN");
    assert_done(host.close(sockets[0]).await);
    host.connect(&url).await;
}

#[tokio::test]
async fn policy_applies_to_websocket_urls() {
    let url = serve(echo).await;
    let mut host = Host::new(false).await;
    assert_error(host.try_connect(&url, &[]).await, "PORT_FORBIDDEN");
    assert_error(
        host.try_connect("ws://127.0.0.1/", &[]).await,
        "TLD_FORBIDDEN",
    );
    assert_error(
        host.try_connect("https://example.com/", &[]).await,
        "SCHEMA_FORBIDDEN",
    );
}

#[tokio::test]
async fn permitted_name_of_a_private_address_is_forbidden() {
    let mut config = test_config("http://127.0.0.1:1".to_owned());
    config.extra_tld.push("localhost".into());
    let mut host = Host::with_config(config).await;
    assert_error(
        host.try_connect("ws://localhost/", &[]).await,
        "ADDRESS_FORBIDDEN",
    );
}

#[tokio::test]
async fn unreachable_server_is_not_fatal() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", server.local_addr().unwrap());
    drop(server);
    let mut host = Host::new(true).await;
    assert_error(host.try_connect(&url, &[]).await, "SENDING_REQUEST");
}

#[tokio::test]
async fn rejected_handshakes() {
    for head in [
        "HTTP/1.1 200 OK\r\n",
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\n",
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: bad\r\n",
    ] {
        let addr = serve_sidecar(head, b"").await;
        let mut host = Host::new(true).await;
        assert_error(
            host.try_connect(&format!("ws://{addr}"), &[]).await,
            "WEBSOCKET_HANDSHAKE_FAILED",
        );
    }
}

#[tokio::test]
async fn host_disconnect_closes_sockets() {
    let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel();
    let url = serve(move |mut stream| {
        let closed = closed_tx.clone();
        async move {
            while let Some(Ok(_)) = stream.next().await {}
            closed.send(()).unwrap();
        }
    })
    .await;
    let mut host = Host::new(true).await;
    host.connect(&url).await;
    drop(host.stream);
    tokio::time::timeout(TIMEOUT, host.module)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TIMEOUT, closed_rx.recv())
        .await
        .expect("socket outlived its connection")
        .unwrap();
}
