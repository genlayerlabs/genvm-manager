use std::collections::HashMap;

fn load_shipped(name: &str) -> serde_json::Value {
    let path = format!("{}/../install/config/{name}", env!("CARGO_MANIFEST_DIR"));
    genvm_common::load_config(HashMap::new(), &path).unwrap()
}

#[test]
fn the_shipped_manager_config_loads() {
    serde_json::from_value::<crate::manager::Config>(load_shipped("genvm-manager.yaml")).unwrap();
}

#[test]
fn the_shipped_llm_config_loads() {
    serde_json::from_value::<crate::llm::config::Config>(load_shipped("genvm-module-llm.yaml"))
        .unwrap();
}

#[test]
fn the_shipped_web_config_loads() {
    serde_json::from_value::<crate::web::config::Config>(load_shipped("genvm-module-web.yaml"))
        .unwrap();
}
