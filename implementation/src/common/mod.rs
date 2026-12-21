use base64::Engine;
use genlayer_calldata as calldata;
use genvm_common::*;
use genvm_modules_interfaces::GenericValue;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use anyhow::{Context, Result};

use crate::scripting;

pub mod proxy;
pub mod token;

#[allow(non_camel_case_types, dead_code)]
pub enum ErrorKind {
    STATUS_NOT_OK,
    READING_BODY,
    SENDING_REQUEST,
    DESERIALIZING,
    ABSENT_HEADER,
    ADDRESS_FORBIDDEN,
    PROXY_UNAVAILABLE,
    Other(String),
}

impl From<ErrorKind> for String {
    fn from(x: ErrorKind) -> String {
        if let ErrorKind::Other(k) = x {
            k
        } else {
            x.to_string()
        }
    }
}

impl ErrorKind {
    #[allow(clippy::inherent_to_string)]
    pub fn to_string(&self) -> String {
        match self {
            ErrorKind::STATUS_NOT_OK => "STATUS_NOT_OK".to_owned(),
            ErrorKind::READING_BODY => "READING_BODY".to_owned(),
            ErrorKind::SENDING_REQUEST => "SENDING_REQUEST".to_owned(),
            ErrorKind::DESERIALIZING => "DESERIALIZING".to_owned(),
            ErrorKind::ABSENT_HEADER => "ABSENT_HEADER".to_owned(),
            ErrorKind::ADDRESS_FORBIDDEN => "ADDRESS_FORBIDDEN".to_owned(),
            ErrorKind::PROXY_UNAVAILABLE => "PROXY_UNAVAILABLE".to_owned(),
            ErrorKind::Other(str) => str.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BudgetExhausted;

impl std::fmt::Display for BudgetExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "INSUFFICIENT_EXECUTION_BUDGET")
    }
}

impl std::error::Error for BudgetExhausted {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModuleError {
    pub causes: Vec<String>,
    pub fatal: bool,
    pub ctx: BTreeMap<String, genvm_modules_interfaces::GenericValue>,
}

impl ModuleError {
    pub fn try_unwrap_dyn(
        err: &(dyn std::error::Error + Send + Sync + 'static),
    ) -> Option<ModuleError> {
        if let Some(e) = err.downcast_ref::<ModuleError>() {
            return Some(e.clone());
        }

        None
    }
}

#[derive(Serialize, Deserialize)]
pub struct ModuleBaseConfig {
    #[serde(default)]
    pub bind_address: Option<String>,

    pub lua_script_path: String,
    pub vm_count: usize,
    pub lua_path: String,

    pub signer_url: Arc<str>,
    pub signer_headers: Arc<BTreeMap<String, String>>,

    pub data_dir: String,
}

pub trait MapUserError {
    type Output;

    fn map_user_error(
        self,
        message: impl Into<String>,
        fatal: bool,
    ) -> Result<Self::Output, anyhow::Error>;

    fn map_user_error_module(
        self,
        message: impl Into<String>,
        fatal: bool,
    ) -> Result<Self::Output, ModuleError>;
}

impl<T, E> MapUserError for Result<T, E>
where
    E: Into<anyhow::Error>,
{
    type Output = T;

    fn map_user_error(
        self,
        message: impl Into<String>,
        fatal: bool,
    ) -> Result<Self::Output, anyhow::Error> {
        self.map_user_error_module(message, fatal)
            .map_err(Into::into)
    }

    fn map_user_error_module(
        self,
        message: impl Into<String>,
        fatal: bool,
    ) -> Result<Self::Output, ModuleError> {
        match self {
            Ok(s) => Ok(s),
            Err(e) => {
                let e = e.into();
                match e.downcast::<ModuleError>() {
                    Ok(mut e) => {
                        e.causes.insert(0, message.into());
                        Err(ModuleError {
                            causes: e.causes,
                            fatal: fatal || e.fatal,
                            ctx: e.ctx,
                        })
                    }
                    Err(e) => Err(ModuleError {
                        causes: vec![message.into()],
                        fatal,
                        ctx: BTreeMap::from([(
                            "rust_error".to_owned(),
                            genvm_modules_interfaces::GenericValue::Str(format!("{e:#}")),
                        )]),
                    }),
                }
            }
        }
    }
}

impl std::fmt::Display for ModuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_string(self) {
            Ok(json) => f.write_str(&json),
            Err(_) => write!(f, "{self:?}"),
        }
    }
}

impl std::error::Error for ModuleError {}

pub type ModuleResult<T> = anyhow::Result<T>;

pub trait WithGenVMId {
    fn genvm_id(&self) -> genvm_modules_interfaces::GenVMId;
}

pub trait MessageHandler<T, R>: Sync + Send {
    fn handle(&self, v: T) -> impl std::future::Future<Output = ModuleResult<R>> + Send;
    fn cleanup(&self) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
}

pub trait MessageHandlerProvider<T, R>: Sync + Send {
    type Ctx: WithGenVMId + Send + Sync + 'static;

    fn create_execution_context(
        &self,
        hello: genvm_modules_interfaces::GenVMHello,
    ) -> anyhow::Result<genvm_common::sync::DArc<Self::Ctx>>;

    fn new_handler(
        &self,
        ctx: genvm_common::sync::DArc<Self::Ctx>,
    ) -> impl std::future::Future<Output = anyhow::Result<impl MessageHandler<T, R>>> + Send;
}

/// Write a length-prefixed message to a stream
/// Format: 4 bytes big-endian length + body
pub(crate) async fn write_message<S: tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    data: &[u8],
) -> anyhow::Result<()> {
    let len = data.len() as u32;
    stream
        .write_all(&len.to_be_bytes())
        .await
        .context("writing message length")?;
    stream
        .write_all(data)
        .await
        .context("writing message body")?;
    stream.flush().await.context("flushing stream")?;
    Ok(())
}

/// Read a length-prefixed message from a stream
/// Format: 4 bytes big-endian length + body
/// Returns None if the stream is closed (EOF on length read)
pub(crate) async fn read_message<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
) -> anyhow::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;

    let mut data = vec![0u8; len];
    stream.read_exact(&mut data).await?;
    Ok(Some(data))
}

async fn loop_one_inner_handle<T, R>(
    handler: &mut impl MessageHandler<T, R>,
    text: &[u8],
) -> ModuleResult<R>
where
    T: calldata::codec::Decode + 'static,
{
    let payload =
        calldata::decode_obj(text).with_context(|| format!("parsing calldata format {text:?}"))?;
    handler
        .handle(payload)
        .await
        .with_context(|| "handling with handler")
}

/// Classify a handler failure into the wire result the executor reads.
///
/// This is the only place the `fatal` flag is spent, and the two outcomes are
/// not interchangeable:
///
/// 1. `FatalError` is turned into a bare `anyhow` by the executor
///    (`executors/v0.4.x/executor/src/modules.rs`, the `Result::FatalError`
///    arm), which lands as `ErrorKind::Internal` in `rt/errors.rs` and finally
///    as `ResultCode::InternalError` in `host/mod.rs`. It has no `RunOk`
///    representation, so the whole contract run is aborted and the contract
///    cannot catch it. Downstream, a node turns any GenVM error into a Timeout
///    vote
/// 2. `UserError` is handed to the runner as `{"error": ...}`, which
///    `genlayer-py-std` raises as a catchable `NondetException`
///
/// Which one an infrastructure fault deserves is settled: (1). If this node's
/// own environment failed, it has no valid observation of the world, and a
/// `UserError` would let it assert to the contract -- and then vote on -- a claim
/// it never observed. The Timeout vote is the truthful "I could not do the
/// work", and consensus has that vote for exactly this case. (2) is for things
/// the run genuinely observed, such as a page that failed to load.
///
/// The cost of (1) is diagnostic, not semantic: `FatalError` carries only a
/// string, so a raiser that wants to stay distinguishable must put a cause in
/// it. [`ModuleError`]'s `Display` is its JSON, so `causes` survives.
///
/// An error that is not a [`ModuleError`] is fatal, so "not a `ModuleError`"
/// and "`fatal: true`" are indistinguishable past this point
pub fn module_error_to_wire<R>(
    err: anyhow::Error,
    genvm_id: genvm_modules_interfaces::GenVMId,
) -> genvm_modules_interfaces::Result<R> {
    match scripting::try_unwrap_any_err(err) {
        Ok(err) => {
            if err.fatal {
                genvm_modules_interfaces::Result::FatalError(format!("{err:#}"))
            } else {
                let res = GenericValue::Map(BTreeMap::from([
                    (
                        "causes".to_owned(),
                        GenericValue::Array(err.causes.into_iter().map(Into::into).collect()),
                    ),
                    ("ctx".to_owned(), GenericValue::Map(err.ctx)),
                ]));
                genvm_modules_interfaces::Result::UserError(res)
            }
        }
        Err(err) => {
            log_error_into!(@operator, &LoggerWithId, error:ah = &err, genvm_id:id = genvm_id.0; "handler fatal error");
            genvm_modules_interfaces::Result::FatalError(format!("{err:#}"))
        }
    }
}

async fn loop_one_inner<T, R, S>(
    handler: &mut impl MessageHandler<T, R>,
    messages: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    stream: &mut S,
    genvm_id: genvm_modules_interfaces::GenVMId,
) -> anyhow::Result<()>
where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
    S: tokio::io::AsyncWrite + Unpin,
{
    while let Some(data) = messages.recv().await {
        let res = loop_one_inner_handle(handler, &data).await;
        let res = match res {
            Ok(res) => genvm_modules_interfaces::Result::Ok(res),
            Err(err) => module_error_to_wire(err, genvm_id),
        };

        let message = calldata::encode_obj(&res);

        write_message(stream, &message)
            .await
            .context("writing message")?;
    }
    Ok(())
}

async fn read_hello<S>(
    stream: &mut S,
) -> anyhow::Result<Option<genvm_modules_interfaces::GenVMHello>>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let Some(data) = read_message(stream)
        .await
        .context("reading module message")?
    else {
        return Ok(None);
    };

    let genvm_hello: genvm_modules_interfaces::GenVMHello =
        calldata::decode_obj(&data).context("decoding GenVMHello")?;

    Ok(Some(genvm_hello))
}

async fn loop_one_impl<T, R, S, P: MessageHandlerProvider<T, R>>(
    handler_provider: Arc<P>,
    stream: &mut S,
    exec_ctx: sync::DArc<P::Ctx>,
) -> anyhow::Result<()>
where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let genvm_id = exec_ctx.genvm_id();

    let (mut reader, mut writer) = tokio::io::split(stream);
    let (messages_tx, mut messages_rx) = tokio::sync::mpsc::channel(1);
    let read = async {
        while let Some(data) = read_message(&mut reader)
            .await
            .context("reading module message")?
        {
            // Never wait for queue space: that would hide EOF during a request.
            messages_tx
                .try_send(data)
                .context("too many pending module requests")?;
        }
        Ok(())
    };
    let mut handler = None;
    let work = async {
        handler = Some(
            handler_provider
                .new_handler(exec_ctx)
                .await
                .context("creating handler")?,
        );
        loop_one_inner(
            handler.as_mut().unwrap(),
            &mut messages_rx,
            &mut writer,
            genvm_id,
        )
        .await
        .context("handling")
    };
    let res = tokio::select! {
        result = read => result,
        result = work => result,
    };

    if let Some(handler) = handler {
        // Preserve synchronous Teardown telemetry without starting another wait after disconnect.
        use futures_util::FutureExt as _;
        if let Some(Err(close)) = handler.cleanup().now_or_never() {
            log_error_into!(@operator, &LoggerWithId, error:ah = &close, genvm_id:id = genvm_id.0; "cleanup error");
        }
    }

    res
}

pub async fn handle_stream<T, R, S, P: MessageHandlerProvider<T, R>>(
    handler_provider: Arc<P>,
    mut stream: S,
    stream_type: &str,
    exec_ctx: Option<sync::DArc<P::Ctx>>,
) where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    log_trace!(stream_type = stream_type; "new connection");

    log_trace!("reading hello");
    let hello = match read_hello(&mut stream).await {
        Err(e) => {
            log_error!(@operator, error:ah = &e; "read hello failed");
            return;
        }
        Ok(None) => return,
        Ok(Some(hello)) => hello,
    };

    log_trace!(hello:serde = genvm_modules_interfaces::redact::redacted_serialize(&hello); "read hello");

    let exec_ctx = if let Some(ctx) = exec_ctx {
        ctx
    } else {
        match handler_provider.create_execution_context(hello) {
            Ok(ctx) => ctx,
            Err(e) => {
                log_error!(@operator, error:ah = &e; "failed to create execution context");
                return;
            }
        }
    };

    let genvm_id = exec_ctx.genvm_id();
    GENVM_ID
        .scope(genvm_id, async {
            log_debug_into!(&LoggerWithId, genvm_id:id = genvm_id.0; "peer accepted");
            if let Err(e) = loop_one_impl(handler_provider, &mut stream, exec_ctx).await {
                log_error_into!(@operator, &LoggerWithId, error:ah = &e, genvm_id:id = genvm_id.0; "internal loop error");
            }
            log_debug_into!(&LoggerWithId, genvm_id:id = genvm_id.0; "peer done");
        })
        .await;
}

async fn loop_one<T, R, P: MessageHandlerProvider<T, R>>(
    handler_provider: Arc<P>,
    stream: tokio::net::TcpStream,
) where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
{
    handle_stream(handler_provider, stream, "tcp", None).await;
}

async fn loop_one_unix<T, R, P: MessageHandlerProvider<T, R>>(
    handler_provider: Arc<P>,
    stream: tokio::net::UnixStream,
) where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
{
    handle_stream(handler_provider, stream, "unix", None).await;
}

const UNIX_PREFIX: &str = "unix://";

pub async fn run_loop<T, R, P: MessageHandlerProvider<T, R> + 'static>(
    bind_address: Option<String>,
    cancel: Arc<genvm_common::cancellation::Token>,
    handler_provider: Arc<P>,
) -> anyhow::Result<()>
where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
{
    let Some(bind_address) = bind_address else {
        // No bind address - just wait for cancellation
        log_info!("no bind_address configured, waiting for cancellation");
        cancel.chan.closed().await;
        return Ok(());
    };

    if let Some(socket_path) = bind_address.strip_prefix(UNIX_PREFIX) {
        run_loop_unix(socket_path, cancel, handler_provider).await
    } else {
        run_loop_tcp(&bind_address, cancel, handler_provider).await
    }
}

async fn run_loop_tcp<T, R, P: MessageHandlerProvider<T, R> + 'static>(
    bind_address: &str,
    cancel: Arc<genvm_common::cancellation::Token>,
    handler_provider: Arc<P>,
) -> anyhow::Result<()>
where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
{
    log_info!(address = bind_address; "trying to bind TCP");

    let listener = tokio::net::TcpListener::bind(bind_address).await?;

    log_info!(address = bind_address, local_address:? = listener.local_addr(); "TCP loop started");

    loop {
        tokio::select! {
            _ = cancel.chan.closed() => {
                log_info!("loop cancelled");
                return Ok(())
            }
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    tokio::spawn(loop_one(handler_provider.clone(), stream));
                } else {
                    log_info!("accepted None");
                    return Ok(())
                }
            }
        }
    }
}

async fn run_loop_unix<T, R, P: MessageHandlerProvider<T, R> + 'static>(
    socket_path: &str,
    cancel: Arc<genvm_common::cancellation::Token>,
    handler_provider: Arc<P>,
) -> anyhow::Result<()>
where
    T: calldata::codec::Decode + 'static,
    R: calldata::codec::Encode<Vec<u8>, Error = std::convert::Infallible> + Send + 'static,
{
    let path = std::path::Path::new(socket_path);
    log_info!(socket_path = socket_path; "trying to bind Unix socket");

    // Clean up stale socket
    if path.exists() {
        std::fs::remove_file(path)
            .with_context(|| format!("removing stale socket {}", socket_path))?;
    }

    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("binding to unix socket {}", socket_path))?;

    log_info!(socket_path = socket_path; "Unix socket loop started");

    // Note: Socket cleanup on cancellation
    let cleanup_path = path.to_owned();
    let _dropper = sync::DropGuard::new(move || {
        if let Err(e) = std::fs::remove_file(&cleanup_path) {
            log_error!(@operator, error:err = &e, socket_path:? = cleanup_path; "cleaning up unix socket failed");
        }
    });

    async {
        loop {
            tokio::select! {
                _ = cancel.chan.closed() => {
                    log_info!("loop cancelled");
                    return Ok(())
                }
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        tokio::spawn(loop_one_unix(handler_provider.clone(), stream));
                    } else {
                        log_info!("accepted None");
                        return Ok(())
                    }
                }
            }
        }
    }
    .await
}

tokio::task_local! {
    static GENVM_ID: genvm_modules_interfaces::GenVMId;
}

pub fn get_genvm_id() -> genvm_modules_interfaces::GenVMId {
    match GENVM_ID.try_with(|f| *f) {
        Ok(v) => v,
        Err(_) => genvm_modules_interfaces::GenVMId(0), // Use 0 as absent/default value
    }
}

// Keep for backward compatibility
pub fn get_cookie() -> Arc<str> {
    Arc::from(get_genvm_id().to_string())
}

#[allow(dead_code)]
pub fn test_with_cookie<F>(
    value: &str,
    f: F,
) -> tokio::task::futures::TaskLocalFuture<genvm_modules_interfaces::GenVMId, F>
where
    F: std::future::Future,
{
    // Parse the string as a u64 for the genvm_id, fallback to 0 if parsing fails
    let genvm_id = value.parse::<u64>().unwrap_or(0);
    GENVM_ID.scope(genvm_modules_interfaces::GenVMId(genvm_id), f)
}

#[allow(dead_code)]
pub fn test_with_genvm_id<F>(
    genvm_id: genvm_modules_interfaces::GenVMId,
    f: F,
) -> tokio::task::futures::TaskLocalFuture<genvm_modules_interfaces::GenVMId, F>
where
    F: std::future::Future,
{
    GENVM_ID.scope(genvm_id, f)
}

#[derive(Debug, Clone, Copy)]
pub struct Timeout(std::time::Duration);

impl Timeout {
    pub const fn from_secs(secs: u64) -> Self {
        Timeout(std::time::Duration::from_secs(secs))
    }

    pub fn to_duration(self) -> std::time::Duration {
        self.0
    }

    fn from_secs_f64_checked(n: f64) -> Result<std::time::Duration, String> {
        if !n.is_finite() || n < 0.0 {
            return Err(format!(
                "timeout must be a finite, non-negative number, got {n}"
            ));
        }
        std::time::Duration::try_from_secs_f64(n).map_err(|e| e.to_string())
    }

    fn parse_str(s: &str) -> Result<std::time::Duration, String> {
        if let Some(v) = s.strip_suffix("ms") {
            v.trim()
                .parse::<f64>()
                .map_err(|e| e.to_string())
                .and_then(|n| Self::from_secs_f64_checked(n / 1000.0))
        } else if let Some(v) = s.strip_suffix('m') {
            v.trim()
                .parse::<f64>()
                .map_err(|e| e.to_string())
                .and_then(|n| Self::from_secs_f64_checked(n * 60.0))
        } else if let Some(v) = s.strip_suffix('s') {
            v.trim()
                .parse::<f64>()
                .map_err(|e| e.to_string())
                .and_then(Self::from_secs_f64_checked)
        } else {
            Err(format!("expected suffix m, s, or ms, got \"{s}\""))
        }
    }
}

impl Serialize for Timeout {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0.as_secs_f64())
    }
}

impl<'de> serde::Deserialize<'de> for Timeout {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TimeoutVisitor;

        impl<'de> serde::de::Visitor<'de> for TimeoutVisitor {
            type Value = Timeout;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a number (seconds) or a string like \"1.5s\", \"500ms\", \"2m\"")
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Timeout, E> {
                Timeout::from_secs_f64_checked(v as f64)
                    .map(Timeout)
                    .map_err(E::custom)
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Timeout, E> {
                Ok(Timeout(std::time::Duration::from_secs(v)))
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Timeout, E> {
                Timeout::from_secs_f64_checked(v)
                    .map(Timeout)
                    .map_err(E::custom)
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Timeout, E> {
                Timeout::parse_str(v).map(Timeout).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(TimeoutVisitor)
    }
}

fn base_client_builder() -> reqwest::ClientBuilder {
    reqwest::ClientBuilder::new()
        .user_agent("reqwest")
        .timeout(std::time::Duration::from_secs(300))
}

/// Whether an IPv4 address is not safe to connect to (not globally routable).
fn ipv4_is_bad(ip: std::net::Ipv4Addr) -> bool {
    if ip.is_unspecified()
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || ip.is_broadcast()
        || ip.is_multicast()
    {
        return true;
    }

    let [a, b, c, _] = ip.octets();
    a == 0                                    // "this" network 0.0.0.0/8
        || a == 10                            // private 10.0.0.0/8
        || (a == 100 && (64..=127).contains(&b)) // CGNAT 100.64.0.0/10
        || a == 127                           // loopback 127.0.0.0/8
        || (a == 169 && b == 254)             // link-local 169.254.0.0/16
        || (a == 172 && (16..=31).contains(&b)) // private 172.16.0.0/12
        || (a == 192 && b == 0 && c == 0)     // IETF protocol assignments 192.0.0.0/24, including .9 and .10
        || (a == 192 && b == 0 && c == 2)     // documentation 192.0.2.0/24
        || (a == 192 && b == 88 && c == 99)   // 6to4 relay anycast 192.88.99.0/24
        || (a == 192 && b == 168)             // private 192.168.0.0/16
        || (a == 198 && (18..=19).contains(&b)) // benchmarking 198.18.0.0/15
        || (a == 198 && b == 51 && c == 100)  // documentation 198.51.100.0/24
        || (a == 203 && b == 0 && c == 113)   // documentation 203.0.113.0/24
        || a >= 224 // multicast 224.0.0.0/4, reserved 240.0.0.0/4, broadcast
}

/// Whether an IPv6 address is not safe to connect to (not globally routable).
fn ipv6_is_bad(ip: std::net::Ipv6Addr) -> bool {
    // an IPv4-mapped address (::ffff:a.b.c.d) is only as good as its IPv4 part
    if let Some(v4) = ip.to_ipv4_mapped() {
        return ipv4_is_bad(v4);
    }

    let s = ip.segments();

    // so are NAT64 64:ff9b::/96 and IPv4-translated ::ffff:0:0:0/96
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] || s[..6] == [0, 0, 0, 0, 0xffff, 0] {
        return ipv4_is_bad(std::net::Ipv4Addr::from(
            (u32::from(s[6]) << 16) | u32::from(s[7]),
        ));
    }

    if ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || ip.is_multicast()
    {
        return true;
    }

    s[..6] == [0; 6]                                         // unspecified, loopback, IPv4-compatible ::/96
        || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1)     // local-use NAT64 64:ff9b:1::/48
        || (s[0] == 0x100 && s[1..4] == [0; 3])              // discard-only 100::/64
        || (s[0] == 0x2001 && s[1] < 0x200)                  // IETF protocol assignments 2001::/23 (Teredo, benchmarking, ORCHID, ORCHIDv2, AMT, AS112)
        || (s[0] == 0x2001 && s[1] == 0xdb8)                 // documentation 2001:db8::/32
        || s[0] == 0x2002                                    // 6to4 2002::/16
        || (s[0] == 0x3fff && s[1] < 0x1000)                 // documentation 3fff::/20
        || s[0] == 0x5f00                                    // SRv6 SIDs 5f00::/16
        || (0xfc00..=0xfdff).contains(&s[0])                 // unique-local fc00::/7
        || (0xfe80..=0xfeff).contains(&s[0])                 // link-local fe80::/10 and site-local fec0::/10
        || s[0] >= 0xff00 // multicast ff00::/8
}

/// Whether a resolved address must not be connected to (SSRF guard).
fn ip_is_bad(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => ipv4_is_bad(v4),
        std::net::IpAddr::V6(v6) => ipv6_is_bad(v6),
    }
}

/// Error returned by [`FilteringResolver`] when every resolved address was
/// dropped as non-globally-routable. Detected in the request error chain by
/// [`is_no_routable_address`] so it can be reported as a non-fatal user error.
#[derive(Debug)]
struct NoRoutableAddress;

impl std::fmt::Display for NoRoutableAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("host resolved only to non-globally-routable addresses")
    }
}

impl std::error::Error for NoRoutableAddress {}

/// Whether `err`'s source chain contains a [`NoRoutableAddress`], i.e. the
/// request failed because the filtering resolver rejected every address the
/// host resolved to.
pub fn is_no_routable_address(err: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = source {
        if e.downcast_ref::<NoRoutableAddress>().is_some() {
            return true;
        }
        source = e.source();
    }
    false
}

/// Resolver that resolves via hickory and drops every address that is not
/// globally routable. This is the SSRF guard for the web module: it prevents a
/// contract from steering the node into the operator's internal network (e.g.
/// link-local, loopback, RFC1918) -- including via a DNS-rebinding attack, since
/// the filtering happens in the very resolver reqwest connects through, leaving
/// no second, unfiltered lookup. The hostname stays in the URL, so TLS SNI,
/// certificate verification and the `Host` header keep working over HTTPS.
struct FilteringResolver {
    inner: Arc<hickory_resolver::TokioResolver>,
}

impl FilteringResolver {
    fn new() -> anyhow::Result<Self> {
        let mut builder = system_resolver_builder()?;
        // look up A and AAAA so "happy eyeballs" works, matching reqwest's own
        // hickory integration
        builder.options_mut().ip_strategy = hickory_resolver::config::LookupIpStrategy::Ipv4AndIpv6;
        let inner = builder
            .build()
            .map_err(|e| anyhow::anyhow!("building hickory resolver: {e}"))?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }
}

type ResolverBuilder =
    hickory_resolver::ResolverBuilder<hickory_resolver::net::runtime::TokioRuntimeProvider>;

#[cfg(not(target_os = "macos"))]
fn system_resolver_builder() -> anyhow::Result<ResolverBuilder> {
    hickory_resolver::TokioResolver::builder_tokio()
        .map_err(|e| anyhow::anyhow!("building hickory resolver: {e}"))
}

/// macOS keeps `/etc/resolv.conf` in sync with its primary resolver; read it the
/// way hickory does on other unixes.
#[cfg(target_os = "macos")]
fn system_resolver_builder() -> anyhow::Result<ResolverBuilder> {
    let data = std::fs::read("/etc/resolv.conf").context("reading /etc/resolv.conf")?;
    let (config, options) = parse_resolv_conf(&data)?;
    let mut builder =
        hickory_resolver::TokioResolver::builder_with_config(config, Default::default());
    *builder.options_mut() = options;
    Ok(builder)
}

#[cfg(any(target_os = "macos", test))]
fn parse_resolv_conf(
    data: &[u8],
) -> anyhow::Result<(
    hickory_resolver::config::ResolverConfig,
    hickory_resolver::config::ResolverOpts,
)> {
    use hickory_resolver::config::{NameServerConfig, ResolverConfig, ResolverOpts};

    let (conf, errors) = resolv_conf::Config::parse_with_errors(data);
    for error in errors {
        log_warn!(@operator, error:err = error; "error parsing resolv.conf");
    }

    let nameservers: Vec<_> = conf
        .nameservers
        .iter()
        .map(|ip| NameServerConfig::udp_and_tcp(ip.into()))
        .collect();
    if nameservers.is_empty() {
        anyhow::bail!("no nameservers in /etc/resolv.conf");
    }
    let search = conf
        .get_last_search_or_domain()
        .filter(|domain| *domain != "--")
        .map(hickory_resolver::proto::rr::Name::from_str_relaxed)
        .collect::<Result<Vec<_>, _>>()
        .context("parsing resolv.conf search domains")?;

    let mut options = ResolverOpts::default();
    options.ndots = conf.ndots.try_into()?;
    options.timeout = std::time::Duration::from_secs(conf.timeout.into());
    options.attempts = conf.attempts.try_into()?;
    options.edns0 = conf.edns0;
    Ok((
        ResolverConfig::from_parts(None, search, nameservers),
        options,
    ))
}

impl reqwest::dns::Resolve for FilteringResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let inner = self.inner.clone();
        Box::pin(async move {
            let lookup = inner.lookup_ip(name.as_str()).await?;
            // reqwest replaces the port `0` here with the port from the request URL
            let addrs: Vec<std::net::SocketAddr> = lookup
                .into_iter()
                .filter(|ip| {
                    let should_filter = ip_is_bad(*ip);
                    if should_filter {
                        log_debug!(ip = ip.to_string(), host = name.as_str(); "filtered non-globally-routable address");
                    }
                    !should_filter
                })
                .map(|ip| std::net::SocketAddr::new(ip, 0))
                .collect();

            if addrs.is_empty() {
                return Err(Box::new(NoRoutableAddress) as Box<dyn std::error::Error + Send + Sync>);
            }

            let addrs: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// A plain client that connects to whatever DNS returns. For trusted endpoints
/// (LLM providers, the signer, allowlisted web hosts).
pub fn create_client_unfiltered() -> anyhow::Result<reqwest::Client> {
    base_client_builder().build().map_err(Into::into)
}

/// Maximum redirect hops, matching reqwest's default policy.
const MAX_REDIRECTS: usize = 10;

/// Redirect policy for the filtering client. reqwest never sends an IP-literal
/// target through the DNS resolver, so a `Location:` pointing straight at e.g.
/// `127.0.0.1` or `169.254.169.254` would bypass the resolver-based SSRF guard.
/// This policy closes that hole by rejecting redirect hops whose host is a
/// non-globally-routable IP literal; hostname targets keep being filtered by the
/// resolver when the next hop connects.
///
/// It also rejects HTTPS->HTTP downgrade redirects: following one would carry
/// any request signature (which does not bind the scheme tightly enough at all
/// receivers) onto a plaintext hop observable and replayable by on-path
/// attackers.
pub fn redirect_policy() -> reqwest::redirect::Policy {
    redirect_policy_with_tlds(&[])
}

pub fn redirect_policy_with_tlds(extra_tld: &[Box<str>]) -> reqwest::redirect::Policy {
    let extra_tld = extra_tld.to_vec();
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let bad = match attempt.url().host() {
            Some(url::Host::Ipv4(ip)) => ip_is_bad(std::net::IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => ip_is_bad(std::net::IpAddr::V6(ip)),
            // hostnames are resolved (and thus filtered) when the hop connects
            _ => false,
        };
        if bad {
            log_warn!(@user, url = attempt.url().as_str(); "redirect to non-globally-routable IP-literal rejected");
            return attempt.error(NoRoutableAddress);
        }
        let downgrade = attempt
            .previous()
            .last()
            .is_some_and(|prev| prev.scheme() == "https" && attempt.url().scheme() == "http");
        if downgrade {
            log_warn!(@user, url = attempt.url().as_str(); "HTTPS->HTTP downgrade redirect rejected");
            return attempt.error(SchemeDowngrade);
        }
        let url = attempt.url();
        let host = url.host_str().unwrap_or_default();
        let tld = host.rsplit('.').next().unwrap_or_default();
        let cause = if !matches!(url.scheme(), "http" | "https") {
            Some("SCHEMA_FORBIDDEN")
        } else if !matches!(url.port(), None | Some(80 | 443)) {
            Some("PORT_FORBIDDEN")
        } else if !crate::web::domains::DOMAINS.contains(&tld)
            && !extra_tld.iter().any(|allowed| allowed.as_ref() == tld)
        {
            Some("TLD_FORBIDDEN")
        } else {
            None
        };
        if let Some(cause) = cause {
            let url = url.as_str().to_owned();
            return attempt.error(ModuleError {
                causes: vec![cause.to_owned()],
                fatal: false,
                ctx: BTreeMap::from([("url".to_owned(), url.into())]),
            });
        }
        attempt.follow()
    })
}

/// Error returned by [`redirect_policy`] when a redirect would downgrade an
/// HTTPS hop to plaintext HTTP.
#[derive(Debug)]
struct SchemeDowngrade;

impl std::fmt::Display for SchemeDowngrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("refusing to follow HTTPS->HTTP downgrade redirect")
    }
}

impl std::error::Error for SchemeDowngrade {}

/// A client whose resolver drops non-globally-routable addresses (see
/// [`FilteringResolver`]) and whose redirect policy rejects non-routable
/// IP-literal hops (see [`redirect_policy`]). For contract-controlled web URLs.
pub fn create_client_filtered() -> anyhow::Result<reqwest::Client> {
    create_client_filtered_with(FilteredClientConfig::default())
}

#[derive(Default, Clone)]
pub struct FilteredClientConfig<'a> {
    pub extra_tld: &'a [Box<str>],
    /// Resolves names and filters addresses in place of [`FilteringResolver`]
    pub proxy: Option<proxy::Endpoint>,
}

pub fn create_client_filtered_with(
    config: FilteredClientConfig<'_>,
) -> anyhow::Result<reqwest::Client> {
    let builder = base_client_builder().redirect(redirect_policy_with_tlds(config.extra_tld));
    let builder = match config.proxy {
        Some(ref proxy) => proxy.apply(builder)?,
        None => {
            let builder = builder.dns_resolver(Arc::new(FilteringResolver::new()?));
            // It would resolve names past the filter
            if proxy::env_is_socks() {
                builder.no_proxy()
            } else {
                builder
            }
        }
    };
    builder.build().map_err(Into::into)
}

pub fn setup_cancels(
    rt: &tokio::runtime::Runtime,
    die_with_parent: bool,
) -> anyhow::Result<Arc<cancellation::Token>> {
    let (token, canceller) = genvm_common::cancellation::make();

    let canceller_cloned = canceller.clone();
    let handle_sigterm = move || {
        // unfortunately, we cannot log here, as log may `malloc` and it will lead to deadlock
        // in case signal handler is invoked from `malloc` itself...
        canceller_cloned();
    };
    unsafe {
        signal_hook::low_level::register(signal_hook::consts::SIGTERM, handle_sigterm.clone())?;
        signal_hook::low_level::register(signal_hook::consts::SIGINT, handle_sigterm)?;
    }

    if die_with_parent {
        let parent_pid = std::os::unix::process::parent_id();
        let token = token.clone();

        log_info!(parent_pid = parent_pid; "monitoring parent pid to exit when it changes");

        rt.spawn(async move {
            loop {
                tokio::select! {
                   _ = tokio::time::sleep(tokio::time::Duration::from_secs(5)) => {
                        let new_parent_pid = std::os::unix::process::parent_id();
                        if new_parent_pid == parent_pid {
                            continue;
                        }

                        log_warn!(@operator, old = parent_pid, new_parent_pid = new_parent_pid; "parent pid changed, closing");
                        canceller();
                   },
                   _ = token.chan.closed() => {
                        break;
                   },
                };
            }
        });
    }

    Ok(token)
}

pub enum LogSinkElement {
    Map(serde_json::Map<String, serde_json::Value>),
    Line(String),
    Raw(Vec<u8>),
}

impl LogSinkElement {
    pub fn into_json(self) -> serde_json::Map<String, serde_json::Value> {
        // the fallback carries the audience of an entry that names none: a line the
        // executor failed to format ours is an operator matter, while a well-formed
        // one from an executor that knows nothing about audiences (v0.2.x) is not
        let (mut map, fallback) = match self {
            LogSinkElement::Map(v) => (v, logger::Audience::Introspector),
            LogSinkElement::Line(text) => (
                serde_json::Map::from_iter([
                    ("level".into(), serde_json::Value::String("info".into())),
                    (
                        "message".into(),
                        serde_json::Value::String("genvm log".into()),
                    ),
                    ("line".into(), text.into()),
                ]),
                logger::Audience::Operator,
            ),
            LogSinkElement::Raw(s) => match serde_json::from_slice(&s) {
                Ok(v) => (v, logger::Audience::Introspector),
                Err(_) => {
                    let mut as_encoded = String::new();
                    base64::prelude::BASE64_STANDARD.encode_string(s, &mut as_encoded);
                    (
                        serde_json::Map::from_iter([
                            ("level".into(), serde_json::Value::String("error".into())),
                            (
                                "message".into(),
                                serde_json::Value::String("genvm log".into()),
                            ),
                            ("line".into(), as_encoded.into()),
                        ]),
                        logger::Audience::Operator,
                    )
                }
            },
        };

        let audience = parse_audience(&map).unwrap_or(fallback);
        let level = map
            .remove("level")
            .unwrap_or_else(|| serde_json::Value::String("info".into()));
        map.remove("audience");

        // `level` and `audience` lead the record, as they do in the executor's own format
        let mut out = serde_json::Map::with_capacity(map.len() + 2);
        out.insert("level".into(), level);
        out.insert(
            "audience".into(),
            serde_json::Value::String(audience.to_string()),
        );
        out.extend(map);

        out
    }
}

fn parse_audience(map: &serde_json::Map<String, serde_json::Value>) -> Option<logger::Audience> {
    use std::str::FromStr;

    logger::Audience::from_str(map.get("audience")?.as_str()?).ok()
}

/// Number of buffered log entries per execution that makes the sink start
/// evicting when not in debug mode. See [`LogSinkInner::push`] for what goes first.
pub const LOG_SINK_LIMIT: usize = 128;

/// Message of the entry that reports the compaction to the node runner
pub const INTROSPECTOR_DROPPED: &str = "introspector logs dropped";

/// What the sink does when it is full. It only ever advances, and it is reached
/// by hitting the cap, so a run that stays under it keeps every line.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Eviction {
    #[default]
    Fresh,
    NoIntrospector,
    Fifo,
}

struct LogSinkEntry {
    audience: logger::Audience,
    data: serde_json::Map<String, serde_json::Value>,
}

impl LogSinkEntry {
    fn new(elem: LogSinkElement) -> Self {
        let data = elem.into_json();

        Self {
            audience: parse_audience(&data).unwrap_or_default(),
            data,
        }
    }

    fn introspector_dropped_marker() -> Self {
        Self::new(LogSinkElement::Map(serde_json::Map::from_iter([
            ("level".into(), serde_json::Value::String("warn".into())),
            (
                "audience".into(),
                serde_json::Value::String(logger::Audience::Operator.to_string()),
            ),
            (
                "message".into(),
                serde_json::Value::String(INTROSPECTOR_DROPPED.into()),
            ),
        ])))
    }
}

fn make_room_for_one(queue: &mut std::collections::VecDeque<LogSinkEntry>) {
    while queue.len() + 1 > LOG_SINK_LIMIT {
        queue.pop_front();
    }
}

#[derive(Default)]
struct LogSinkState {
    queue: std::collections::VecDeque<LogSinkEntry>,
    eviction: Eviction,
}

#[derive(Default)]
pub struct LogSinkInner {
    /// Per execution: every sink has its own eviction state.
    state: std::sync::Mutex<LogSinkState>,
    debug: bool,
}

impl LogSinkInner {
    pub fn new(debug: bool) -> Self {
        Self {
            state: Default::default(),
            debug,
        }
    }

    /// Appends an entry. In debug mode the sink is unbounded; otherwise it holds at
    /// most [`LOG_SINK_LIMIT`] entries: the first overflow sacrifices every
    /// introspector entry, and only a later one starts dropping the oldest of any
    /// audience.
    pub fn push(&self, elem: LogSinkElement) {
        let entry = LogSinkEntry::new(elem);

        let mut state = self.state.lock().unwrap();

        if self.debug {
            state.queue.push_back(entry);
            return;
        }

        // introspector entries are sacrificed for good: once the cap was hit they are
        // never wanted back, not even by the fifo phase
        if state.eviction != Eviction::Fresh && entry.audience == logger::Audience::Introspector {
            return;
        }

        if state.queue.len() + 1 > LOG_SINK_LIMIT {
            if state.eviction == Eviction::Fresh {
                state
                    .queue
                    .retain(|e| e.audience != logger::Audience::Introspector);
                state.eviction = Eviction::NoIntrospector;

                // the marker is an entry like any other and takes a slot of its own
                make_room_for_one(&mut state.queue);
                state
                    .queue
                    .push_back(LogSinkEntry::introspector_dropped_marker());

                // the entry that triggered the compaction is subject to it too
                if entry.audience == logger::Audience::Introspector {
                    return;
                }
            } else {
                state.eviction = Eviction::Fifo;
            }

            make_room_for_one(&mut state.queue);
        }

        state.queue.push_back(entry);
    }

    pub fn buffered(&self) -> usize {
        self.state.lock().unwrap().queue.len()
    }

    pub fn drain(&self) -> Vec<serde_json::Map<String, serde_json::Value>> {
        let mut state = self.state.lock().unwrap();

        state.queue.drain(..).map(|e| e.data).collect()
    }
}

pub type LogSink = Arc<LogSinkInner>;

pub static GENVM_BY_ID_LOGGER: std::sync::LazyLock<
    papaya::HashMap<genvm_modules_interfaces::GenVMId, LogSink>,
> = std::sync::LazyLock::new(Default::default);

pub struct LoggerWithId;

fn get_logger_sink(record: &genvm_common::logger::Record<'_>) -> Option<LogSink> {
    let Some((_, genvm_common::logger::Capture::Id(genvm_id))) =
        record.kv.iter().find(|x| x.0 == "genvm_id")
    else {
        return None;
    };
    let genvm_id = *genvm_id;

    GENVM_BY_ID_LOGGER
        .pin()
        .get(&genvm_modules_interfaces::GenVMId(genvm_id))
        .cloned()
}

impl genvm_common::logger::ILogger for LoggerWithId {
    fn try_log(
        &self,
        record: genvm_common::logger::Record<'_>,
    ) -> std::result::Result<(), genvm_common::logger::Error> {
        let Some(sink) = get_logger_sink(&record) else {
            if let Some(l) = genvm_common::logger::__LOGGER.get() {
                return l.try_log(record);
            } else {
                return Ok(());
            }
        };

        let mut buf = Vec::new();
        genvm_common::logger::log_into_buffer(&mut buf, record, Default::default())?;

        sink.push(LogSinkElement::Raw(buf));

        Ok(())
    }

    fn enabled(&self, callsite: genvm_common::logger::Callsite) -> bool {
        if let Some(l) = genvm_common::logger::__LOGGER.get() {
            l.enabled(callsite)
        } else {
            false
        }
    }
}

pub mod tests {
    use std::sync::{Arc, Once};

    use genvm_common::logger;

    static INIT: Once = Once::new();

    pub fn setup() {
        INIT.call_once(|| {
            let base_conf = genvm_common::BaseConfig {
                blocking_threads: 0,
                log_disable: Default::default(),
                log_level: logger::Level::Trace,
                threads: 0,
            };
            base_conf.setup_logging(std::io::stdout()).unwrap();
        });
    }

    /// Consumes a request head, as a server must before answering: hyper fails
    /// a request whose response arrives before the request is written
    pub async fn read_request_head(client: &mut tokio::net::TcpStream) -> Vec<u8> {
        use tokio::io::AsyncReadExt as _;

        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && client.read(&mut byte).await.unwrap() == 1 {
            head.push(byte[0]);
        }
        head
    }

    pub fn create_test_client() -> reqwest::Client {
        reqwest::ClientBuilder::new()
            .user_agent("reqwest")
            .timeout(std::time::Duration::from_secs(40))
            .build()
            .unwrap()
    }

    /// A plain client with no DNS filtering. Production code goes through
    /// [`super::create_client_filtered`]; this exists for tests that need a
    /// vanilla client.
    pub fn create_client() -> anyhow::Result<reqwest::Client> {
        super::base_client_builder().build().map_err(Into::into)
    }

    /// A `package.path` fragment for the `llm_policy` package, which the shipped
    /// llm dispatch script requires. It ships from the unhardcoded-engine
    /// submodule; a clone without submodules gets told what to run.
    pub fn llm_policy_lua_path() -> String {
        let root = std::path::PathBuf::from("../libs/unhardcoded-engine")
            .canonicalize()
            .expect(
                "libs/unhardcoded-engine is missing; \
                 run `git submodule update --init libs/unhardcoded-engine`",
            );
        format!("{}/?.lua", root.to_str().unwrap())
    }

    pub fn get_hello() -> Arc<genvm_modules_interfaces::GenVMHello> {
        Arc::new(genvm_modules_interfaces::GenVMHello {
            genvm_id: genvm_modules_interfaces::GenVMId(999),
            role: genvm_modules_interfaces::Role::Leader,
            host_data: genvm_modules_interfaces::HostData {
                node_address: "test_node_address".to_owned(),
                tx_id: "test_tx_id".to_owned(),
                rest: Default::default(),
            },
            gas_data: std::collections::BTreeMap::new(),
            initial_time_units_allocation: 0,
        })
    }
}

#[cfg(test)]
mod resolv_conf_tests {
    use super::parse_resolv_conf as parse;
    use std::net::IpAddr;

    #[test]
    fn no_nameservers_is_an_error() {
        assert!(parse(b"search example.com\n").is_err());
        assert!(parse(b"").is_err());
    }

    #[test]
    fn nameservers_search_and_options() {
        let (config, options) = parse(
            b"nameserver 192.0.2.1\nnameserver fe80::1%en0\nsearch a.example b.example\noptions ndots:3 timeout:1 attempts:4 edns0\n",
        )
        .unwrap();
        let ips: Vec<IpAddr> = config.name_servers().iter().map(|ns| ns.ip).collect();
        assert_eq!(
            ips,
            [
                "192.0.2.1".parse::<IpAddr>().unwrap(),
                "fe80::1".parse().unwrap()
            ]
        );
        let search: Vec<String> = config.search().iter().map(|n| n.to_string()).collect();
        assert_eq!(search, ["a.example", "b.example"]);

        assert_eq!(options.ndots, 3);
        assert_eq!(options.timeout, std::time::Duration::from_secs(1));
        assert_eq!(options.attempts, 4);
        assert!(options.edns0);
    }

    #[test]
    fn dash_dash_search_is_skipped() {
        let (config, _) = parse(b"nameserver 192.0.2.1\nsearch --\n").unwrap();
        assert!(config.search().is_empty());
    }

    #[test]
    fn unparseable_lines_are_skipped() {
        let (config, _) = parse(b"nameserver 192.0.2.1\nbogus line\n").unwrap();
        assert_eq!(config.name_servers().len(), 1);
    }
}

#[cfg(test)]
mod ip_filter_tests {
    use super::ip_is_bad;
    use std::net::IpAddr;

    fn bad(s: &str) -> bool {
        ip_is_bad(s.parse::<IpAddr>().unwrap())
    }

    #[test]
    fn ipv4_classification() {
        // not globally routable
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.0.1",
            "192.0.0.9",
            "192.0.0.255",
            "192.0.2.1",
            "192.88.99.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "240.0.0.1",
            "0.255.255.255",
        ] {
            assert!(bad(ip), "{ip} should be filtered");
        }

        // globally routable
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "172.15.0.1",
            "172.32.0.1",
            "100.63.0.1",
            "93.184.216.34",
            "192.0.1.1",
            "192.88.98.1",
            "192.88.100.1",
            "198.17.255.255",
            "198.20.0.1",
            "198.51.101.1",
            "203.0.114.1",
            "223.255.255.255",
            "1.0.0.0",
        ] {
            assert!(!bad(ip), "{ip} should be allowed");
        }
    }

    #[test]
    fn ipv6_classification() {
        // not globally routable
        for ip in [
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
            "::ffff:169.254.169.254",
            "::ffff:0:127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
            "::127.0.0.1",
            "::8.8.8.8",
            "100::1",
            "2001::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:db8::1",
            "2002::1",
            "2002:7f00:1::1",
            "3fff::1",
            "3fff:fff:ffff::1",
            "5f00::1",
            "fec0::1",
            "febf::1",
        ] {
            assert!(bad(ip), "{ip} should be filtered");
        }

        // globally routable
        for ip in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "100:0:0:1::1",
            "2000::1",
            "2001:200::1",
            "2001:4860::1",
            "2001:db9::1",
            "2003::1",
            "3ffe::1",
            "3fff:1000::1",
            "5f01::1",
            "64:ff9b:2::1",
        ] {
            assert!(!bad(ip), "{ip} should be allowed");
        }
    }
}

#[cfg(test)]
mod wire_result_tests {
    use super::*;

    use genvm_modules_interfaces::Result as WireResult;

    const ID: genvm_modules_interfaces::GenVMId = genvm_modules_interfaces::GenVMId(7);

    fn module_error(fatal: bool) -> anyhow::Error {
        ModuleError {
            causes: vec![ErrorKind::STATUS_NOT_OK.into()],
            fatal,
            ctx: BTreeMap::from([("status".to_owned(), GenericValue::from(500u16))]),
        }
        .into()
    }

    /// The classification survives calldata encoding, which is what the executor
    /// actually reads off the socket
    fn roundtrip(res: WireResult<String>) -> WireResult<String> {
        let bytes = calldata::encode_obj(&res);
        calldata::decode_obj(&bytes).unwrap()
    }

    // -- fatal: the run is aborted, the contract cannot catch it --------

    #[test]
    fn fatal_module_error_becomes_fatal_error() {
        let res: WireResult<String> = module_error_to_wire(module_error(true), ID);

        match roundtrip(res) {
            WireResult::FatalError(msg) => {
                assert!(msg.contains("STATUS_NOT_OK"), "unexpected message: {msg}")
            }
            WireResult::Ok(_) | WireResult::UserError(_) => {
                panic!("a fatal module error must become FatalError")
            }
        }
    }

    /// An error that never was a [`ModuleError`] carries no fatality flag at
    /// all, and is treated as fatal
    #[test]
    fn plain_error_becomes_fatal_error() {
        let res: WireResult<String> =
            module_error_to_wire(anyhow::anyhow!("something unclassified"), ID);

        match roundtrip(res) {
            WireResult::FatalError(msg) => assert!(
                msg.contains("something unclassified"),
                "unexpected message: {msg}"
            ),
            WireResult::Ok(_) | WireResult::UserError(_) => {
                panic!("an unclassified error must become FatalError")
            }
        }
    }

    // -- non-fatal: a catchable NondetException for the contract ---------

    #[test]
    fn non_fatal_module_error_becomes_user_error() {
        let res: WireResult<String> = module_error_to_wire(module_error(false), ID);

        let WireResult::UserError(value) = roundtrip(res) else {
            panic!("a non-fatal module error must become UserError")
        };

        let GenericValue::Map(map) = value else {
            panic!("expected a map, got {value:?}")
        };

        let Some(GenericValue::Array(causes)) = map.get("causes") else {
            panic!("expected an array of causes in {map:?}")
        };
        let [GenericValue::Str(cause)] = &causes[..] else {
            panic!("expected exactly one cause, got {causes:?}")
        };
        assert_eq!(cause, "STATUS_NOT_OK");

        let Some(GenericValue::Map(ctx)) = map.get("ctx") else {
            panic!("expected a ctx map in {map:?}")
        };
        let Some(GenericValue::Number(status)) = ctx.get("status") else {
            panic!("expected a numeric status in {ctx:?}")
        };
        assert_eq!(*status, num_bigint::BigInt::from(500));
    }
}
