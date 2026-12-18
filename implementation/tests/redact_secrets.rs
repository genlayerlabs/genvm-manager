//! Secret-named fields never leave a module script through `user_error` or `log_json`

use std::collections::BTreeMap;
use std::sync::Arc;

use genvm_common::*;

use genvm_modules::common;
use genvm_modules::scripting;

struct TestCtx {
    scripting: scripting::CtxPart,
}

async fn load_vm() -> scripting::UserVM<(), (), TestCtx> {
    common::tests::setup();

    let mut cwd = std::env::current_dir().unwrap();
    cwd.pop();
    cwd.push("install");
    cwd.push("lib");
    cwd.push("genvm-lua");
    let extra_path = format!("{}/?.lua", cwd.canonicalize().unwrap().to_str().unwrap());

    let conf = sync::DArc::new(common::ModuleBaseConfig {
        bind_address: None,
        vm_count: 1,
        lua_script_path: "".to_owned(),
        lua_path: extra_path,
        signer_headers: Arc::new(BTreeMap::new()),
        signer_url: Arc::from(""),
        data_dir: String::new(),
    });

    let uvm = scripting::UserVM::create(
        &conf.clone(),
        |_| async { Ok(()) },
        Box::new(move |vm, table, ctx: &sync::DArc<TestCtx>| {
            let scripting = ctx.gep(|x| &x.scripting);
            scripting::setup_lua_default_ctx(scripting, vm, table)?;
            Ok(())
        }),
    )
    .await
    .unwrap();

    let script = std::fs::read_to_string("tests/lua/redact_secrets.lua").unwrap();
    uvm.vm.load(script).exec().unwrap();
    uvm
}

/// What the host receives for the error `TestUserError` raises
async fn wire_error(fatal: bool) -> String {
    let uvm = load_vm().await;

    let f: mlua::Function = uvm.vm.globals().get("TestUserError").unwrap();
    let err = f.call_async::<()>(fatal).await.unwrap_err();

    let wire = common::module_error_to_wire::<()>(
        anyhow::Error::from(err),
        genvm_modules_interfaces::GenVMId(0),
    );
    serde_json::to_string(&wire).unwrap()
}

#[tokio::test]
async fn user_error_ctx_is_redacted() {
    let raw = wire_error(false).await;

    assert!(!raw.contains("SECRET"), "{raw}");
    assert!(raw.contains("<redacted>"), "{raw}");
    assert!(raw.contains("visible-model"), "{raw}");
    assert!(raw.contains("NO_PROVIDER_FOR_PROMPT"), "{raw}");
    assert!(raw.contains("\"max_tokens\":77"), "{raw}");
}

#[tokio::test]
async fn fatal_user_error_ctx_is_redacted() {
    let raw = wire_error(true).await;

    assert!(!raw.contains("SECRET"), "{raw}");
    assert!(raw.contains("<redacted>"), "{raw}");
    assert!(raw.contains("NO_PROVIDER_FOR_PROMPT"), "{raw}");
}

#[tokio::test]
async fn lib_log_is_redacted() {
    let uvm = load_vm().await;

    let sink = Arc::new(common::LogSinkInner::new(true));
    common::GENVM_BY_ID_LOGGER
        .pin()
        .insert(genvm_modules_interfaces::GenVMId(0), sink.clone());

    let f: mlua::Function = uvm.vm.globals().get("TestLog").unwrap();
    f.call_async::<()>(()).await.unwrap();

    let logged = serde_json::to_string(&sink.drain()).unwrap();
    assert!(logged.contains("script_log: hello"), "{logged}");
    assert!(!logged.contains("SECRET"), "{logged}");
    assert!(logged.contains("<redacted>"), "{logged}");
    assert!(logged.contains("visible-model"), "{logged}");
}
