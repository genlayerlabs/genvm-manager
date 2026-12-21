use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use futures_util::{SinkExt as _, StreamExt as _};
use genvm_modules_interfaces::{web as web_iface, GenericValue};
use reqwest::header;
use tokio_tungstenite::tungstenite::{self, protocol};

use crate::{
    common::{self, ModuleError},
    scripting,
};

/// Bounds the sockets of one GenVM run. The executor limits each sub-VM below this
pub(super) const MAX_OPEN: usize = 16;
/// Bounds a message in either direction, whatever RAM the contract has left. An
/// open socket can buffer about this much
pub(super) const MAX_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

const HANDSHAKE_TIMEOUT: common::Timeout = common::Timeout::from_secs(30);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Headers that belong to the handshake itself, besides `sec-websocket-*`
const HANDSHAKE_HEADERS: &[&str] = &["connection", "upgrade"];

type Stream = tokio_tungstenite::WebSocketStream<reqwest::Upgraded>;

/// NOTE: when changing fields, also update install/lib/genvm-lua/lib-web.lua
#[derive(Debug, serde::Deserialize)]
pub struct ConnectRequest {
    pub url: url::Url,
    #[serde(default)]
    pub headers: BTreeMap<String, bytes::Bytes>,
    #[serde(default)]
    pub protocols: Vec<String>,
    /// Skip the SSRF guard. Set by the script for hosts in `always_allow_hosts`
    #[serde(default)]
    pub unfiltered: bool,
}

#[derive(Default)]
struct State {
    last_id: u64,
    open: BTreeMap<u64, Stream>,
}

/// Sockets opened over one module connection.
///
/// An operation takes its socket out of the table and puts it back only while
/// the socket is still usable, so a failed or cancelled one closes it.
#[derive(Default)]
pub struct Sockets(Mutex<State>);

fn error<const N: usize>(cause: &str, ctx: [(&str, GenericValue); N]) -> anyhow::Error {
    ModuleError {
        causes: vec![cause.to_owned()],
        fatal: false,
        ctx: ctx.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
    }
    .into()
}

fn stream_error(err: tungstenite::Error) -> anyhow::Error {
    match err {
        tungstenite::Error::Capacity(_) => message_too_large(MAX_MESSAGE_SIZE),
        err => error("WEBSOCKET_CLOSED", [("rust_error", err.to_string().into())]),
    }
}

fn message_too_large(limit: usize) -> anyhow::Error {
    error(
        "WEBSOCKET_MESSAGE_TOO_LARGE",
        [("limit", (limit as f64).into())],
    )
}

fn closed_by_peer(frame: Option<protocol::CloseFrame>) -> anyhow::Error {
    match frame {
        None => error("WEBSOCKET_CLOSED", []),
        Some(frame) => error(
            "WEBSOCKET_CLOSED",
            [
                ("code", u16::from(frame.code).into()),
                ("reason", frame.reason.to_string().into()),
            ],
        ),
    }
}

async fn close_stream(mut stream: Stream) {
    // The peer may be gone or not reading; either way the socket is dropped.
    // `Sink::close` also flushes a pending reply to the peer's close frame
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, futures_util::SinkExt::close(&mut stream)).await;
}

async fn next_message(stream: &mut Stream) -> anyhow::Result<web_iface::WebSocketMessage> {
    use tungstenite::Message;

    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => {
                return Ok(web_iface::WebSocketMessage::Text(text.to_string()))
            }
            Some(Ok(Message::Binary(data))) => {
                return Ok(web_iface::WebSocketMessage::Binary(data.into()))
            }
            // tungstenite answers pings itself
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Ok(Message::Close(frame))) => return Err(closed_by_peer(frame)),
            Some(Err(err)) => return Err(stream_error(err)),
            None => return Err(closed_by_peer(None)),
        }
    }
}

fn message_len(message: &web_iface::WebSocketMessage) -> usize {
    match message {
        web_iface::WebSocketMessage::Text(text) => text.len(),
        web_iface::WebSocketMessage::Binary(data) => data.len(),
    }
}

/// Checks the server's side of the handshake (RFC 6455, section 4.1) and
/// returns the subprotocol it chose
fn check_handshake(
    response: &reqwest::Response,
    key: &str,
    offered: &[String],
) -> Result<Option<String>, &'static str> {
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|value: &header::HeaderValue| value.to_str().ok())
    };

    if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        return Err("status is not 101");
    }
    if !header(header::UPGRADE).is_some_and(|x| x.eq_ignore_ascii_case("websocket")) {
        return Err("bad `upgrade` header");
    }
    if !response
        .headers()
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    {
        return Err("bad `connection` header");
    }
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    if header(header::SEC_WEBSOCKET_ACCEPT) != Some(accept.as_str()) {
        return Err("bad `sec-websocket-accept` header");
    }
    if response
        .headers()
        .contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
    {
        return Err("server chose an extension that was not offered");
    }
    let mut protocols = response
        .headers()
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter();
    let Some(chosen) = protocols.next() else {
        return Ok(None);
    };
    if protocols.next().is_some() {
        return Err("server chose several subprotocols");
    }
    match chosen.to_str() {
        Ok(chosen) if offered.iter().any(|x| x == chosen) => Ok(Some(chosen.to_owned())),
        _ => Err("server chose a subprotocol that was not offered"),
    }
}

async fn open(
    request: ConnectRequest,
    metrics: &scripting::Metrics,
) -> anyhow::Result<(Stream, Option<String>)> {
    let ConnectRequest {
        mut url,
        headers,
        protocols,
        unfiltered,
    } = request;
    let original_url = url.to_string();

    let http_scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        scheme => {
            return Err(error(
                "SCHEMA_FORBIDDEN",
                [
                    ("schema", scheme.to_owned().into()),
                    ("url", original_url.into()),
                ],
            ))
        }
    };
    url.set_scheme(http_scheme)
        .expect("special schemes are interchangeable");

    let mut request = scripting::Request {
        method: web_iface::RequestMethod::GET,
        url,
        headers,
        response_body_max_size: None,
        body: None,
        sign: false,
        json: false,
        error_on_status: false,
        timeout: Some(HANDSHAKE_TIMEOUT),
        unfiltered,
        headers_normalized: false,
    };
    request.normalize_headers();
    request.headers.retain(|name, _| {
        !HANDSHAKE_HEADERS.contains(&name.as_str()) && !name.starts_with("sec-websocket-")
    });

    let key = tungstenite::handshake::client::generate_key();
    let client = common::create_websocket_client(unfiltered)?;
    let mut request = request
        .into_reqwest(&client)?
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, &key);
    if !protocols.is_empty() {
        request = request.header(header::SEC_WEBSOCKET_PROTOCOL, protocols.join(", "));
    }

    metrics.requests_count.increment();
    let response = request
        .send()
        .await
        .map_err(|err| scripting::map_send_error(&original_url, err))?;

    let handshake_error = |reason: String, status: u16| {
        error(
            "WEBSOCKET_HANDSHAKE_FAILED",
            [
                ("url", original_url.clone().into()),
                ("status", status.into()),
                ("reason", reason.into()),
            ],
        )
    };
    let status = response.status().as_u16();
    let protocol = check_handshake(&response, &key, &protocols)
        .map_err(|reason| handshake_error(reason.to_owned(), status))?;
    let upgraded = response
        .upgrade()
        .await
        .map_err(|err| handshake_error(err.to_string(), status))?;

    let config = protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_MESSAGE_SIZE));
    let stream = Stream::from_raw_socket(upgraded, protocol::Role::Client, Some(config)).await;

    Ok((stream, protocol))
}

impl Sockets {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    fn take(&self, socket: u64) -> anyhow::Result<Stream> {
        self.state()
            .open
            .remove(&socket)
            .ok_or_else(|| closed_by_peer(None))
    }

    fn put_back(&self, socket: u64, stream: Stream) {
        self.state().open.insert(socket, stream);
    }

    pub async fn connect(
        &self,
        request: ConnectRequest,
        metrics: &scripting::Metrics,
    ) -> anyhow::Result<web_iface::WebSocket> {
        if self.state().open.len() >= MAX_OPEN {
            return Err(error(
                "WEBSOCKET_TOO_MANY_OPEN",
                [("limit", (MAX_OPEN as u32).into())],
            ));
        }

        let (stream, protocol) = open(request, metrics).await?;

        let mut state = self.state();
        state.last_id += 1;
        let socket = state.last_id;
        state.open.insert(socket, stream);

        Ok(web_iface::WebSocket { socket, protocol })
    }

    /// A message over the limit is not sent, and the socket stays open
    pub async fn send(
        &self,
        payload: web_iface::WebSocketSendPayload,
        metrics: &scripting::Metrics,
    ) -> anyhow::Result<()> {
        let len = message_len(&payload.message);
        if len > MAX_MESSAGE_SIZE {
            return Err(message_too_large(MAX_MESSAGE_SIZE));
        }
        let mut stream = self.take(payload.socket)?;
        let message = match payload.message {
            web_iface::WebSocketMessage::Text(text) => tungstenite::Message::text(text),
            web_iface::WebSocketMessage::Binary(data) => tungstenite::Message::binary(data),
        };

        // A timed out send may be half written, so the socket cannot be reused
        tokio::time::timeout(SEND_TIMEOUT, stream.send(message))
            .await
            .map_err(|_| error("WEBSOCKET_CLOSED", [("timed_out", true.into())]))?
            .map_err(stream_error)?;

        metrics.tx_bytes.add(len as u64);
        self.put_back(payload.socket, stream);
        Ok(())
    }

    /// The socket stays open after a timeout
    pub async fn receive(
        &self,
        socket: u64,
        timeout: Duration,
        size_limit: usize,
        metrics: &scripting::Metrics,
    ) -> anyhow::Result<web_iface::WebSocketMessage> {
        let mut stream = self.take(socket)?;

        let message = match tokio::time::timeout(timeout, next_message(&mut stream)).await {
            Ok(Ok(message)) => message,
            Ok(Err(err)) => {
                close_stream(stream).await;
                return Err(err);
            }
            Err(_) => {
                self.put_back(socket, stream);
                return Err(error("WEBSOCKET_TIMEOUT", []));
            }
        };

        let len = message_len(&message);
        metrics.rx_bytes.add(len as u64);
        if len > size_limit {
            close_stream(stream).await;
            return Err(message_too_large(size_limit));
        }

        self.put_back(socket, stream);
        Ok(message)
    }

    pub async fn close(&self, socket: u64) {
        if let Ok(stream) = self.take(socket) {
            close_stream(stream).await;
        }
    }

    /// Drops every socket without a closing handshake
    pub fn clear(&self) {
        self.state().open.clear();
    }
}
