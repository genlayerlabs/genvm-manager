pub mod pool;
pub mod rat;

pub(crate) mod cancellation;
mod ctx;

use anyhow::Context as _;
use genvm_common::{sync::DArc, *};
use genvm_modules_interfaces::GenericValue;
use mlua::LuaSerdeExt;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, future::Future, sync::Arc};

use crate::common::{self, ModuleError};

pub use ctx::filters;
pub use ctx::req::Request;
pub use ctx::CtxPart;
pub use ctx::Metrics;

unsafe extern "C-unwind" {
    fn luaopen_lsqlite3(state: *mut mlua::lua_State) -> std::ffi::c_int;
}

pub fn preload_lsqlite3(vm: &mlua::Lua) -> anyhow::Result<()> {
    let func = unsafe { vm.create_c_function(luaopen_lsqlite3)? };
    let preload: mlua::Table = vm
        .globals()
        .get::<mlua::Table>("package")?
        .get::<mlua::Table>("preload")?;
    preload.set("lsqlite3", func)?;
    Ok(())
}

pub struct LuaDArc<T: 'static>(pub DArc<T>);

impl<T: Send + Sync + 'static> mlua::UserData for LuaDArc<T> {}

impl<T: 'static> std::ops::Deref for LuaDArc<T> {
    type Target = DArc<T>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub type CtxCreator<R, E> =
    dyn Fn(&mlua::Lua, &mlua::Table, &sync::DArc<E>) -> anyhow::Result<R> + Send + Sync;

pub struct UserVM<T, R, E: 'static> {
    pub vm: mlua::Lua,
    pub data: T,

    ctx_creator: Box<CtxCreator<R, E>>,
}

pub fn anyhow_to_lua_error(e: anyhow::Error) -> mlua::Error {
    match e.downcast::<mlua::Error>() {
        Ok(e) => e,
        Err(e) => match e.downcast::<ModuleError>() {
            Ok(e) => mlua::Error::external(e),
            Err(e) => {
                // we may need to *relocate* to allow other type checks
                mlua::Error::external(e.into_boxed_dyn_error())
            }
        },
    }
}

/// `web`: enables the web DNS/redirect policy for contract requests
pub fn create_ctx_part(
    hello: &Arc<genvm_modules_interfaces::GenVMHello>,
    base_config: &sync::DArc<common::ModuleBaseConfig>,
    metrics: sync::DArc<Metrics>,
    web: Option<common::FilteredClientConfig<'_>>,
) -> anyhow::Result<ctx::CtxPart> {
    let mut sign_vars = BTreeMap::new();

    sign_vars.insert(
        "node_address".to_owned(),
        hello.host_data.node_address.clone(),
    );
    sign_vars.insert("tx_id".to_owned(), hello.host_data.tx_id.clone());
    for (k, v) in &hello.host_data.rest {
        if let serde_json::Value::String(s) = v {
            sign_vars.insert(k.clone(), s.clone());
        }
    }

    let client_unfiltered = common::create_client_unfiltered()?;
    let proxy = web.as_ref().and_then(|web| web.proxy.clone());
    let client = if let Some(web) = web {
        common::create_client_filtered_with(web)?
    } else {
        client_unfiltered.clone()
    };

    Ok(ctx::CtxPart {
        hello: hello.clone(),
        client,
        client_unfiltered,
        proxy,
        node_address: hello.host_data.node_address.clone(),
        sign_vars,
        sign_headers: base_config.signer_headers.clone(),
        sign_url: base_config.signer_url.clone(),
        metrics,
    })
}

pub fn setup_lua_default_ctx(
    ctx: sync::DArc<ctx::CtxPart>,
    vm: &mlua::Lua,
    table: &mlua::Table,
) -> anyhow::Result<()> {
    let hello_value = vm.to_value_with(&ctx.hello, DEFAULT_LUA_SER_OPTIONS)?;
    let my_ctx = vm.create_userdata(LuaDArc(ctx))?;
    table.set("__ctx_dflt", my_ctx)?;
    let hello_value = hello_value
        .as_table()
        .ok_or_else(|| mlua::Error::external("expected hello value to be a table"))?;

    for kv in hello_value.pairs() {
        let (k, v): (mlua::Value, mlua::Value) = kv?;
        table.set(k, v)?;
    }

    Ok(())
}

pub fn create_default_ctx(
    hello: &Arc<genvm_modules_interfaces::GenVMHello>,
    base_config: sync::DArc<common::ModuleBaseConfig>,
    metrics: sync::DArc<Metrics>,
    vm: &mlua::Lua,
    table: &mlua::Table,
) -> anyhow::Result<sync::DArc<ctx::CtxPart>> {
    let ctx_part = sync::DArc::new(create_ctx_part(hello, &base_config, metrics, None)?);
    setup_lua_default_ctx(ctx_part.clone(), vm, table)?;
    Ok(ctx_part)
}

impl<T, R, E> UserVM<T, R, E> {
    pub fn create_ctx(&self, ctx: &sync::DArc<E>) -> anyhow::Result<(R, mlua::Value)> {
        let table = self.vm.create_table()?;

        let res = (self.ctx_creator)(&self.vm, &table, ctx)?;

        Ok((res, mlua::Value::Table(table)))
    }

    pub async fn create<F>(
        mod_config: &common::ModuleBaseConfig,
        data_getter: impl FnOnce(mlua::Lua) -> F,
        ctx_creator: Box<CtxCreator<R, E>>,
    ) -> anyhow::Result<Self>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        use mlua::StdLib;

        let lua_libs = StdLib::COROUTINE
            | StdLib::TABLE
            | StdLib::IO
            | StdLib::STRING
            | StdLib::MATH
            | StdLib::PACKAGE
            | StdLib::OS;

        let vm = mlua::Lua::new_with(lua_libs, mlua::LuaOptions::default())?;

        vm.load_std_libs(lua_libs).context("loading stdlib")?;

        // Set the module search paths on this Lua state directly. Lua 5.3's
        // `require` reads `package.path`/`package.cpath` (there is no in-Lua
        // `LUA_PATH` global as in Lua 5.0). Doing it per-state avoids mutating
        // the process-global LUA_PATH/LUA_CPATH env vars, which raced across the
        // Web and LLM VM pools initializing concurrently in the same process.
        let package: mlua::Table = vm.globals().get("package")?;
        package.set("path", mod_config.lua_path.as_str())?;
        package.set("cpath", mod_config.lua_path.replace(".lua", ".so"))?;

        preload_lsqlite3(&vm).context("preloading lsqlite3")?;

        vm.globals().set(
            "__dflt",
            ctx::dflt::create_global(&vm, mod_config).context("creating global for __dflt")?,
        )?;

        rat::register_rat_global(&vm).context("registering rat global")?;

        Ok(Self {
            data: data_getter(vm.clone()).await?,
            vm,
            ctx_creator,
        })
    }

    pub async fn call_fn<RR>(
        &self,
        f: &mlua::Function,
        args: impl mlua::IntoLuaMulti,
    ) -> anyhow::Result<RR>
    where
        RR: mlua::FromLuaMulti,
    {
        let _operations = cancellation::Guard::enter(&self.vm)?;
        let res = f.call_async(args).await;

        match res {
            Ok(res) => Ok(res),
            Err(mlua::Error::ExternalError(e)) => Err(anyhow::Error::from(e)),
            Err(mlua::Error::WithContext { context, cause }) => {
                Err(anyhow::Error::from(cause).context(context))
            }
            Err(e) => Err(anyhow::Error::from(e)),
        }
    }
}

pub const DEFAULT_LUA_SER_OPTIONS: mlua::serde::SerializeOptions =
    mlua::serde::SerializeOptions::new()
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false);

pub async fn load_script<P>(vm: &mlua::Lua, path: P) -> anyhow::Result<()>
where
    P: AsRef<std::path::Path> + Into<String> + std::fmt::Debug,
{
    let _operations = cancellation::Guard::enter(vm)?;
    let script_contents = std::fs::read_to_string(&path)
        .with_context(|| format!("reading script from {:?}", path))?;
    let chunk = vm.load(script_contents);

    let mut name = String::from("@");
    name.push_str(&path.into());

    let chunk = chunk.set_name(name);
    chunk.exec_async().await?;

    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub status: u16,

    pub headers: BTreeMap<String, bytes::Bytes>,

    #[serde(with = "serde_bytes")]
    pub body: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResponseJSON {
    pub status: u16,

    pub headers: BTreeMap<String, bytes::Bytes>,

    pub body: serde_json::Value,
}

/// Map a failed `send()` to a module error. A request rejected because the
/// filtering resolver dropped every resolved address (SSRF guard) becomes a
/// **non-fatal** `ADDRESS_FORBIDDEN`, and so does one the proxy refused; redirect
/// policy errors retain their cause. A broken proxy is `PROXY_UNAVAILABLE`.
/// Other failures become fatal `SENDING_REQUEST` errors.
fn map_send_error(url: &str, err: reqwest::Error) -> anyhow::Error {
    use common::proxy::Fault;

    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(error) = source {
        if let Some(module_err) = error.downcast_ref::<ModuleError>() {
            return module_err.clone().into();
        }
        source = error.source();
    }
    let proxy_fault = common::proxy::fault(&err);
    let (cause, fatal) = match &proxy_fault {
        Some(Fault::Proxy(_)) => (common::ErrorKind::PROXY_UNAVAILABLE, true),
        Some(Fault::Forbidden) => (common::ErrorKind::ADDRESS_FORBIDDEN, false),
        None if common::is_no_routable_address(&err) => {
            (common::ErrorKind::ADDRESS_FORBIDDEN, false)
        }
        Some(Fault::Destination) | None => (common::ErrorKind::SENDING_REQUEST, true),
    };
    let causes = vec![cause.into()];
    let mut ctx = BTreeMap::from([
        ("url".to_owned(), GenericValue::Str(url.to_owned())),
        ("rust_error".to_owned(), GenericValue::Str(err.to_string())),
    ]);
    if err.is_timeout() {
        ctx.insert("timed_out".to_owned(), GenericValue::Bool(true));
    }
    if let Some(Fault::Proxy(error)) = proxy_fault {
        ctx.insert("proxy_error".to_owned(), GenericValue::Str(error));
    }
    ModuleError { causes, fatal, ctx }.into()
}

#[derive(Debug, thiserror::Error)]
#[error("response body size exceeds limit of {0} bytes")]
struct BodyLimitExceeded(usize);

async fn read_response_body_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    if limit == usize::MAX {
        return Ok(response.bytes().await?.to_vec());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(BodyLimitExceeded(limit).into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Headers as shown in an error: values of secret-named headers are replaced
fn diagnostic_headers(headers: BTreeMap<String, bytes::Bytes>) -> GenericValue {
    GenericValue::Map(BTreeMap::from_iter(headers.into_iter().map(|(k, v)| {
        let v = if genvm_modules_interfaces::redact::is_secret_key(&k) {
            GenericValue::Str(genvm_modules_interfaces::redact::REDACTED.to_owned())
        } else {
            GenericValue::Bytes(v.to_vec())
        };
        (k, v)
    })))
}

/// `body_limit_exceeded` tells a body over the caller's limit apart from a
/// transport that broke mid-read: only the former is a property of the response
fn reading_body_error(
    url: &str,
    status: u16,
    error: anyhow::Error,
    headers: BTreeMap<String, bytes::Bytes>,
) -> anyhow::Error {
    let mut ctx = BTreeMap::from([
        ("url".to_owned(), GenericValue::Str(url.to_owned())),
        ("status".to_string(), GenericValue::Number(status.into())),
        (
            "rust_error".to_owned(),
            GenericValue::Str(error.to_string()),
        ),
        ("headers".to_owned(), diagnostic_headers(headers)),
    ]);
    if error.is::<BodyLimitExceeded>() {
        ctx.insert("body_limit_exceeded".to_owned(), GenericValue::Bool(true));
    }
    ModuleError {
        causes: vec![common::ErrorKind::READING_BODY.into()],
        fatal: true,
        ctx,
    }
    .into()
}

/// Records the request body size (application layer) before sending.
/// Streaming bodies cannot be cloned and are not counted.
fn count_tx_bytes(metrics: &DArc<Metrics>, request: &reqwest::RequestBuilder) {
    if let Some(req) = request.try_clone().and_then(|r| r.build().ok()) {
        if let Some(b) = req.body().and_then(|b| b.as_bytes()) {
            metrics.tx_bytes.add(b.len() as u64);
        }
    }
}

pub async fn send_request_get_lua_compatible_response_bytes(
    metrics: &DArc<Metrics>,
    url: &str,
    request: reqwest::RequestBuilder,
    error_on_status: bool,
    body_size_limit: usize,
) -> anyhow::Result<Response> {
    metrics.requests_count.increment();
    let lock = stats::tracker::Time::new(metrics.gep(|x| &x.requests_time));

    count_tx_bytes(metrics, &request);
    let response = request.send().await.map_err(|e| map_send_error(url, e))?;

    let status = response.status().as_u16();
    let mut new_headers = BTreeMap::<String, bytes::Bytes>::new();
    for (k, v) in response.headers() {
        new_headers.insert(
            k.as_str().to_owned(),
            bytes::Bytes::copy_from_slice(v.as_bytes()),
        );
    }

    let body = read_response_body_limited(response, body_size_limit).await;
    std::mem::drop(lock);

    let body = match body {
        Ok(body) => body,
        Err(e) => return Err(reading_body_error(url, status, e, new_headers)),
    };

    metrics.rx_bytes.add(body.len() as u64);
    log_trace!(len = body.len(); "read body");

    if error_on_status && status != 200 {
        return Err(ModuleError {
            causes: vec![common::ErrorKind::STATUS_NOT_OK.into()],
            fatal: true,
            ctx: BTreeMap::from([
                ("url".to_owned(), GenericValue::Str(url.to_owned())),
                ("status".to_string(), GenericValue::from(status)),
                ("headers".to_owned(), diagnostic_headers(new_headers)),
                (
                    "body".to_owned(),
                    GenericValue::Bytes(genvm_modules_interfaces::redact::redact_body(&body)),
                ),
            ]),
        }
        .into());
    }

    Ok(Response {
        status,
        headers: new_headers,
        body,
    })
}

pub async fn send_request_get_lua_compatible_response_json(
    metrics: &DArc<Metrics>,
    url: &str,
    request: reqwest::RequestBuilder,
    error_on_status: bool,
    body_size_limit: usize,
) -> anyhow::Result<ResponseJSON> {
    metrics.requests_count.increment();
    let lock = stats::tracker::Time::new(metrics.gep(|x| &x.requests_time));

    count_tx_bytes(metrics, &request);
    let response = request.send().await.map_err(|e| map_send_error(url, e))?;

    let status = response.status().as_u16();
    let mut new_headers = BTreeMap::<String, bytes::Bytes>::new();
    for (k, v) in response.headers() {
        new_headers.insert(
            k.as_str().to_owned(),
            bytes::Bytes::copy_from_slice(v.as_bytes()),
        );
    }

    let body = read_response_body_limited(response, body_size_limit).await;
    std::mem::drop(lock);

    let body = match body {
        Ok(body) => body,
        Err(e) => return Err(reading_body_error(url, status, e, new_headers)),
    };

    metrics.rx_bytes.add(body.len() as u64);
    let body_len = body.len();
    let body: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(e) => {
            return Err(ModuleError {
                causes: vec![common::ErrorKind::DESERIALIZING.into()],
                fatal: true,
                ctx: BTreeMap::from([
                    ("url".to_owned(), GenericValue::Str(url.to_owned())),
                    ("status".to_string(), GenericValue::from(status)),
                    ("rust_error".to_owned(), GenericValue::Str(e.to_string())),
                    ("headers".to_owned(), diagnostic_headers(new_headers)),
                    (
                        "body".to_owned(),
                        GenericValue::Bytes(genvm_modules_interfaces::redact::redact_body(&body)),
                    ),
                ]),
            }
            .into());
        }
    };

    log_trace!(len = body_len; "read body");

    if error_on_status && status != 200 {
        let mut ctx = BTreeMap::from([
            ("url".to_owned(), GenericValue::Str(url.to_owned())),
            ("status".to_string(), GenericValue::from(status)),
            ("headers".to_owned(), diagnostic_headers(new_headers)),
        ]);
        // Calldata has no float type: a body with a non-integer number cannot
        // be carried, so the error keeps its status and says why the body is gone
        match GenericValue::try_from(genvm_modules_interfaces::redact::redacted_json(&body)) {
            Ok(body) => ctx.insert("body".to_owned(), body),
            Err(e) => ctx.insert("body_error".to_owned(), GenericValue::Str(e.to_string())),
        };
        return Err(ModuleError {
            causes: vec![common::ErrorKind::STATUS_NOT_OK.into()],
            fatal: true,
            ctx,
        }
        .into());
    }

    Ok(ResponseJSON {
        status,
        headers: new_headers,
        body,
    })
}

pub fn try_unwrap_any_err(err: anyhow::Error) -> Result<ModuleError, anyhow::Error> {
    match err.downcast::<ModuleError>() {
        Ok(e) => Ok(e),
        Err(err) => {
            if let Some(e) = err.downcast_ref::<mlua::Error>() {
                ctx::try_unwrap_err(e).ok_or(err)
            } else {
                Err(err)
            }
        }
    }
}
