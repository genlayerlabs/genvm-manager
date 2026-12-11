use std::sync::Arc;

pub struct ExecutionContext {
    pub hello: Arc<genvm_modules_interfaces::GenVMHello>,
    pub llm: Option<LlmSubContext>,
    pub web: Option<WebSubContext>,
}

pub struct LlmSubContext {
    pub scripting: crate::scripting::CtxPart,
    pub module: crate::llm::ctx::CtxPart,
}

pub struct WebSubContext {
    pub scripting: crate::scripting::CtxPart,
}

/// `llm` and `web` are null for a module the run did not use
pub fn collect_module_metrics(
    ctx: Option<&ExecutionContext>,
) -> serde_json::Map<String, serde_json::Value> {
    let llm = ctx
        .and_then(|x| x.llm.as_ref())
        .map(|ctx| serde_json::to_value(&*ctx.module.metrics).unwrap_or_default());
    let web = ctx
        .and_then(|x| x.web.as_ref())
        .map(|ctx| serde_json::to_value(&*ctx.scripting.metrics).unwrap_or_default());
    serde_json::Map::from_iter([
        ("llm".to_owned(), llm.unwrap_or_default()),
        ("web".to_owned(), web.unwrap_or_default()),
    ])
}

impl crate::common::WithGenVMId for ExecutionContext {
    fn genvm_id(&self) -> genvm_modules_interfaces::GenVMId {
        self.hello.genvm_id
    }
}

impl crate::common::WithGenVMId for LlmSubContext {
    fn genvm_id(&self) -> genvm_modules_interfaces::GenVMId {
        self.scripting.hello.genvm_id
    }
}

impl crate::common::WithGenVMId for WebSubContext {
    fn genvm_id(&self) -> genvm_modules_interfaces::GenVMId {
        self.scripting.hello.genvm_id
    }
}
