use anyhow::Context as _;
use mlua::LuaSerdeExt;

use crate::scripting;

use super::{config, domains, websocket};

pub struct VMData {
    pub render: mlua::Function,
    pub request: mlua::Function,
    /// Absent in operator scripts that predate WebSockets
    pub websocket_connect: Option<mlua::Function>,
}

#[derive(Default)]
pub struct CtxPart {
    //pub dflt_ctx: Arc<scripting::CtxPart>,
    //pub config: sync::DArc<config::Config>,
    pub sockets: websocket::Sockets,
}

impl mlua::UserData for CtxPart {}

pub fn create_global(vm: &mlua::Lua, config: &config::Config) -> anyhow::Result<mlua::Value> {
    let web = vm.create_table()?;

    web.set(
        "config",
        vm.to_value_with(config, scripting::DEFAULT_LUA_SER_OPTIONS)?,
    )?;

    let webdrivers = vm.create_table()?;
    for host in &config.webdriver_host {
        let headers = vm.create_table()?;
        if let Some(token) = host.token(&config.webdriver_token) {
            headers.set("Authorization", format!("Bearer {token}"))?;
        }
        let entry = vm.create_table()?;
        entry.set("url", host.url.as_str())?;
        entry.set("headers", headers)?;
        webdrivers.push(entry)?;
    }
    web.set("webdrivers", webdrivers)?;

    let tld = vm.create_table_from(domains::DOMAINS.iter().map(|k| (*k, true)))?;
    for k in &config.extra_tld {
        tld.set(&**k, true)?;
    }
    web.set("allowed_tld", tld)?;

    web.set(
        "websocket_connect",
        scripting::cancellation::create_async_function(
            vm,
            |vm: mlua::Lua, (ctx, request): (mlua::Table, mlua::Value)| async move {
                let web: mlua::UserDataRef<CtxPart> = ctx.get("__ctx_web")?;
                let dflt: mlua::UserDataRef<scripting::LuaDArc<scripting::CtxPart>> =
                    ctx.get("__ctx_dflt")?;
                let request: websocket::ConnectRequest = vm
                    .from_value(request)
                    .with_context(|| "deserializing websocket request")
                    .map_err(scripting::anyhow_to_lua_error)?;

                let socket = web
                    .sockets
                    .connect(request, &dflt.metrics)
                    .await
                    .map_err(scripting::anyhow_to_lua_error)?;

                vm.to_value_with(&socket, scripting::DEFAULT_LUA_SER_OPTIONS)
            },
        )?,
    )?;

    Ok(mlua::Value::Table(web))
}
